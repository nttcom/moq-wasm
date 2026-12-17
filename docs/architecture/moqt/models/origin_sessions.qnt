// A model of one track of `OriginalPublisher` (crates/moqt/src/modules/moqt/domains/original_publisher.rs)
// served to sessions that may both SUBSCRIBE to it and be sent a PUBLISH of
// it, with the Forward State of each outlet and the demand reported to a
// producer that publishes on demand. `origin.qnt` keeps subscribers and
// PUBLISH peers apart; here one session is both.
//
// Code mapping (original_publisher.rs):
// - `OutletState` is the code's `OutletState`, whose `Serving` holds the
//   Forward State; `Demand` is `OriginTrack::demand`.
// - `publish` is two actions: `publish` checks that the session has no
//   outlet under `state`, then `state` is unlocked while `publishing` stays
//   held across the PUBLISH_OK await; `registerPublish` pushes the Published
//   outlet and calls `outlets_changed`.
// - `accept_subscribe` is one action, `handleSubscribe`: it holds `state`
//   from the check to the outlet push, but never takes `publishing`.
// - `apply_update` through `lock_state_knowing`: an update of a SUBSCRIBE is
//   known at once; the model lets the peer update a PUBLISH only once
//   `publish` registered it, which is where the lock wait puts it.
// - `release` through `Outlet::release`: a Subscribed outlet is removed, a
//   Published one becomes Released; `outlets_changed`.
// - `end_track`: waits for `publishing`, takes every outlet (Released ones
//   too), sets `demand` to None and `lifecycle` to Ended. Its PUBLISH_DONE
//   ends each subscription on its connection, even one the peer is
//   unsubscribing from: that UNSUBSCRIBE finds no request.
// - `publish_on_demand`: reports `wanted()` and keeps it.
// - `outlets_changed`: sends `wanted()` when it changed.
// Code mapping (version/track_subscriptions.rs, draft-18 §5.1): the
// connection of each session records the SUBSCRIBEs it received and the
// PUBLISHes this side sent there, both in this side's publisher role.
// - `receiveSubscribe` is `TrackSubscriptions::received`, run before the
//   `Subscribe` event reaches `OriginalPublisher`: it refuses the SUBSCRIBE
//   with DUPLICATE_SUBSCRIPTION while the session's PUBLISH of the track
//   holds the role, awaiting PUBLISH_OK or answered.
// - `publish` includes `TrackSubscriptions::sent`: it fails the PUBLISH
//   unsent while a SUBSCRIBE the connection received holds the role, and
//   `publish` then returns.
// The peer's own record of the track, which withdraws its unanswered
// SUBSCRIBE for the PUBLISH, is not modeled: this side refuses that
// SUBSCRIBE anyway, since the PUBLISH went out before it arrived.
// A session's move to another connection, after which `publish` drops the
// session's Released outlet, is not modeled.
// Session disconnect is not modeled: the OriginalPublisher is never told of a closed
// connection, but a client session's migration task turns every request of a
// connection it retires into an UNSUBSCRIBE the OriginalPublisher releases
// (session/migration_task.rs `Router::retire`), and the final Disconnected
// ends the client session that owns the OriginalPublisher (client/routes.rs `route`).
//
// Switches:
// - PEER_SUBSCRIBES_WHILE_PUBLISHED: the peer may SUBSCRIBE to a track it
//   already accepted a PUBLISH of, as a peer that keeps no record of its
//   subscriptions does (draft-18 §5.1 makes this side refuse it). On in
//   `_current`.
// - REFUSE_SUBSCRIBE: `receiveSubscribe` refuses a SUBSCRIBE that meets the
//   session's PUBLISH of the track.
// - REFUSE_PUBLISH: `publish` sends no PUBLISH to a session whose SUBSCRIBE
//   the connection received but `accept_subscribe` has not handled yet.
// - REFRESH_ON_RELEASE: `release` calls `outlets_changed` (the code does).
//
// Commands (from docs/architecture/moqt/models, Java 21+ on PATH):
//   quint typecheck origin_sessions.qnt
//   quint run --main origin_sessions_current --invariant safety --max-samples 5000 --max-steps 30 origin_sessions.qnt
//   quint verify --backend tlc --main origin_sessions_current --invariant safety origin_sessions.qnt
//   (likewise for origin_sessions_without_subscribe_refusal,
//   origin_sessions_without_publish_refusal, origin_sessions_without_release_refresh)
//
// Model-based test (original_publisher/model_based_tests/origin_sessions.rs):
// each session of the model is a draft-18 session. A peer writes each
// message in the action where it arrives: `sendSubscribe`, `sendUnsubscribe`
// and `peerUnsubscribesPublish` only decide, and the SUBSCRIBE or
// UNSUBSCRIBE goes out in `receiveSubscribe`, `releaseSubscribe` or
// `releasePublish`. The peer forgets its own record of the track before each
// SUBSCRIBE, since the model leaves it out.
module origin_sessions {
  const SESSIONS: Set[str]
  const PEER_SUBSCRIBES_WHILE_PUBLISHED: bool
  const REFUSE_SUBSCRIBE: bool
  const REFUSE_PUBLISH: bool
  const REFRESH_ON_RELEASE: bool

  // `Outlet` of one request: its `kind` and `forward`.
  type OutletState =
    | NoOutlet
    | Serving(bool)  // Subscribed or Published, with its Forward State
    | Released       // a PUBLISH the peer unsubscribed from

  // A SUBSCRIBE of the session, as the session sees it.
  type SubscribeState =
    | SIdle
    | SSent(bool)     // in flight, with its Forward State
    | SReceived(bool) // admitted by the connection, `OriginalPublisher` yet to handle it
    | SActive         // SUBSCRIBE_OK received
    | SUnsubscribing  // UNSUBSCRIBE in flight

  // A PUBLISH sent to the session, as the session sees it.
  type PublishState =
    | PIdle
    | POffered        // PUBLISH in flight; `publishing` held
    | PAccepted(bool) // PUBLISH_OK sent with its Forward State; not registered yet
    | PActive
    | PUnsubscribing

  // `OriginTrack::demand`: None, or the last `TrackDemand.wanted` sent.
  type Demand = NoDemand | Reported(bool)

  type State = {
    ended: bool,
    subOutlets: str -> OutletState,
    pubOutlets: str -> OutletState,
    // The session whose `publish` holds `publishing`, or "".
    publishing: str,
    demand: Demand,
    subscribes: str -> SubscribeState,
    publishes: str -> PublishState,
  }

  var s: State

  pure val NOBODY = ""

  pure def isServing(o: OutletState): bool = match o {
    | Serving(_) => true
    | _ => false
  }

  pure def forwards(o: OutletState): bool = match o {
    | Serving(f) => f
    | _ => false
  }

  pure def hasOutlet(o: OutletState): bool = o != NoOutlet

  // `OriginTrack::wanted`
  def wantedIn(st: State): bool =
    SESSIONS.exists(x => forwards(st.subOutlets.get(x)) or forwards(st.pubOutlets.get(x)))

  // `OriginTrack::outlets_changed`
  def refreshed(st: State): State = match st.demand {
    | NoDemand => st
    | Reported(_) => { ...st, demand: Reported(wantedIn(st)) }
  }

  action init = s' = {
    ended: false,
    subOutlets: SESSIONS.mapBy(_ => NoOutlet),
    pubOutlets: SESSIONS.mapBy(_ => NoOutlet),
    publishing: NOBODY,
    demand: NoDemand,
    subscribes: SESSIONS.mapBy(_ => SIdle),
    publishes: SESSIONS.mapBy(_ => PIdle),
  }

  // `ensure_track` of the registered track.
  action ensureTrack = all {
    s.ended,
    s' = { ...s, ended: false },
  }

  action publishOnDemand = all {
    s.demand == NoDemand,
    s' = { ...s, demand: Reported(wantedIn(s)) },
  }

  action endTrack = all {
    s.publishing == NOBODY,
    s' = {
      ...s,
      ended: true,
      subOutlets: SESSIONS.mapBy(_ => NoOutlet),
      pubOutlets: SESSIONS.mapBy(_ => NoOutlet),
      demand: NoDemand,
      subscribes: SESSIONS.mapBy(x =>
        if (Set(SActive, SUnsubscribing).contains(s.subscribes.get(x))) SIdle
        else s.subscribes.get(x)),
      publishes: SESSIONS.mapBy(x =>
        if (Set(PActive, PUnsubscribing).contains(s.publishes.get(x))) PIdle
        else s.publishes.get(x)),
    },
  }

  // The session knows it takes the track by PUBLISH once it sent PUBLISH_OK.
  def peerTakesPublish(x: str): bool = match s.publishes.get(x) {
    | PIdle => false
    | POffered => false
    | _ => true
  }

  action sendSubscribe(x: str, forward: bool): bool = all {
    s.subscribes.get(x) == SIdle,
    PEER_SUBSCRIBES_WHILE_PUBLISHED or not(peerTakesPublish(x)),
    s' = { ...s, subscribes: s.subscribes.set(x, SSent(forward)) },
  }

  pure def sentForward(st: SubscribeState): bool = match st {
    | SSent(f) => f
    | _ => false
  }

  pure def isSent(st: SubscribeState): bool = match st {
    | SSent(_) => true
    | _ => false
  }

  pure def receivedForward(st: SubscribeState): bool = match st {
    | SReceived(f) => f
    | _ => false
  }

  pure def isReceived(st: SubscribeState): bool = match st {
    | SReceived(_) => true
    | _ => false
  }

  // The session's SUBSCRIBE holds the track on its connection from its
  // arrival to its end.
  def subscribeHolds(x: str): bool = match s.subscribes.get(x) {
    | SIdle => false
    | SSent(_) => false
    | _ => true
  }

  // The PUBLISH sent to the session holds the track on its connection from
  // its sending to its end.
  def publishHolds(x: str): bool = s.publishes.get(x) != PIdle

  // `TrackSubscriptions::received`: DUPLICATE_SUBSCRIPTION, or the
  // `Subscribe` event for `OriginalPublisher`.
  action receiveSubscribe(x: str): bool = all {
    isSent(s.subscribes.get(x)),
    if (REFUSE_SUBSCRIBE and publishHolds(x))
      s' = { ...s, subscribes: s.subscribes.set(x, SIdle) }
    else
      s' = { ...s, subscribes: s.subscribes.set(x, SReceived(sentForward(s.subscribes.get(x)))) },
  }

  // `handle(SessionEvent::Subscribe)` → `accept_subscribe`, under `state`
  // only. An ended track is answered TRACK_DOES_NOT_EXIST by the caller.
  action handleSubscribe(x: str): bool = all {
    isReceived(s.subscribes.get(x)),
    if (s.ended) s' = { ...s, subscribes: s.subscribes.set(x, SIdle) }
    else s' = refreshed({
      ...s,
      subOutlets: s.subOutlets.set(x, Serving(receivedForward(s.subscribes.get(x)))),
      subscribes: s.subscribes.set(x, SActive),
    }),
  }

  // SUBSCRIBE_UPDATE / REQUEST_UPDATE through `apply_update`.
  action updateSubscribe(x: str, forward: bool): bool = all {
    s.subscribes.get(x) == SActive,
    isServing(s.subOutlets.get(x)),
    s' = refreshed({ ...s, subOutlets: s.subOutlets.set(x, Serving(forward)) }),
  }

  action sendUnsubscribe(x: str): bool = all {
    s.subscribes.get(x) == SActive,
    s' = { ...s, subscribes: s.subscribes.set(x, SUnsubscribing) },
  }

  def afterRelease(st: State): State = if (REFRESH_ON_RELEASE) refreshed(st) else st

  // `release` of the SUBSCRIBE. `lock_state_knowing` knows it at once.
  action releaseSubscribe(x: str): bool = all {
    s.subscribes.get(x) == SUnsubscribing,
    s' = afterRelease({
      ...s,
      subOutlets: s.subOutlets.set(x, NoOutlet),
      subscribes: s.subscribes.set(x, SIdle),
    }),
  }

  // `publish` up to the PUBLISH_OK await: a no-op while the session has an
  // outlet of the track (`Released` included), or while its connection
  // refuses to send the PUBLISH.
  action publish(x: str): bool = all {
    s.publishing == NOBODY,
    s.publishes.get(x) == PIdle,
    not(hasOutlet(s.subOutlets.get(x))),
    not(hasOutlet(s.pubOutlets.get(x))),
    not(REFUSE_PUBLISH and subscribeHolds(x)),
    s' = { ...s, publishing: x, publishes: s.publishes.set(x, POffered) },
  }

  action peerAcceptsPublish(x: str, forward: bool): bool = all {
    s.publishes.get(x) == POffered,
    s' = { ...s, publishes: s.publishes.set(x, PAccepted(forward)) },
  }

  action peerRefusesPublish(x: str): bool = all {
    s.publishes.get(x) == POffered,
    s' = { ...s, publishing: NOBODY, publishes: s.publishes.set(x, PIdle) },
  }

  // `publish` after PUBLISH_OK: registers the Published outlet, takes the
  // track up again and drops `publishing`.
  pure def acceptedForward(st: PublishState): bool = match st {
    | PAccepted(f) => f
    | _ => false
  }

  pure def isAccepted(st: PublishState): bool = match st {
    | PAccepted(_) => true
    | _ => false
  }

  action registerPublish(x: str): bool = all {
    isAccepted(s.publishes.get(x)),
    s' = refreshed({
      ...s,
      ended: false,
      pubOutlets: s.pubOutlets.set(x, Serving(acceptedForward(s.publishes.get(x)))),
      publishing: NOBODY,
      publishes: s.publishes.set(x, PActive),
    }),
  }

  action updatePublish(x: str, forward: bool): bool = all {
    s.publishes.get(x) == PActive,
    isServing(s.pubOutlets.get(x)),
    s' = refreshed({ ...s, pubOutlets: s.pubOutlets.set(x, Serving(forward)) }),
  }

  action peerUnsubscribesPublish(x: str): bool = all {
    s.publishes.get(x) == PActive,
    s' = { ...s, publishes: s.publishes.set(x, PUnsubscribing) },
  }

  // `release` of the PUBLISH: its outlet stays as Released.
  action releasePublish(x: str): bool = all {
    s.publishes.get(x) == PUnsubscribing,
    s' = afterRelease({
      ...s,
      pubOutlets:
        if (isServing(s.pubOutlets.get(x))) s.pubOutlets.set(x, Released)
        else s.pubOutlets,
      publishes: s.publishes.set(x, PIdle),
    }),
  }

  action sessionStep = {
    nondet x = oneOf(SESSIONS)
    nondet forward = oneOf(Set(true, false))
    any {
      sendSubscribe(x, forward),
      receiveSubscribe(x),
      handleSubscribe(x),
      updateSubscribe(x, forward),
      sendUnsubscribe(x),
      releaseSubscribe(x),
      publish(x),
      peerAcceptsPublish(x, forward),
      peerRefusesPublish(x),
      registerPublish(x),
      updatePublish(x, forward),
      peerUnsubscribesPublish(x),
      releasePublish(x),
    }
  }

  action step = any {
    ensureTrack,
    publishOnDemand,
    endTrack,
    sessionStep,
  }

  // A session is served the track by at most one outlet, so it is sent each
  // object at most once. `publish` is documented as a no-op while the peer
  // takes the track, and draft-18 §5.1 allows one subscription per track and
  // role on a connection.
  val oneOutletPerSession: bool =
    SESSIONS.forall(x =>
      not(isServing(s.subOutlets.get(x)) and isServing(s.pubOutlets.get(x))))

  // While the track is published on demand, the producer was last told
  // whether some serving outlet is in Forward State 1.
  val demandMatchesOutlets: bool = match s.demand {
    | NoDemand => true
    | Reported(w) => w == wantedIn(s)
  }

  val safety: bool = and {
    oneOutletPerSession,
    demandMatchesOutlets,
  }
}

// expect: ok
module origin_sessions_current {
  import origin_sessions(
    SESSIONS = Set("a", "b"),
    PEER_SUBSCRIBES_WHILE_PUBLISHED = true,
    REFUSE_SUBSCRIBE = true,
    REFUSE_PUBLISH = true,
    REFRESH_ON_RELEASE = true,
  ).*
}

// `origin_sessions_current` with the track ended less often, so that
// subscriptions and PUBLISHes take more steps between two ends.
// mbt: modules::moqt::domains::original_publisher::model_based_tests::origin_sessions::the_code_follows_every_trace_of_the_model --max-steps 30
module origin_sessions_replay {
  import origin_sessions(
    SESSIONS = Set("a", "b"),
    PEER_SUBSCRIBES_WHILE_PUBLISHED = true,
    REFUSE_SUBSCRIBE = true,
    REFUSE_PUBLISH = true,
    REFRESH_ON_RELEASE = true,
  ) as model

  action init = model::init

  action step = any {
    model::ensureTrack,
    model::publishOnDemand,
    model::endTrack,
    model::sessionStep,
    model::sessionStep,
    model::sessionStep,
    model::sessionStep,
    model::sessionStep,
    model::sessionStep,
  }

  val safety = model::safety
}

// A SUBSCRIBE crossing the PUBLISH is served alongside it.
// expect: violation
module origin_sessions_without_subscribe_refusal {
  import origin_sessions(
    SESSIONS = Set("a", "b"),
    PEER_SUBSCRIBES_WHILE_PUBLISHED = true,
    REFUSE_SUBSCRIBE = false,
    REFUSE_PUBLISH = true,
    REFRESH_ON_RELEASE = true,
  ).*
}

// A PUBLISH sent before `OriginalPublisher` handles a SUBSCRIBE the
// connection already admitted is served alongside it.
// expect: violation
module origin_sessions_without_publish_refusal {
  import origin_sessions(
    SESSIONS = Set("a", "b"),
    PEER_SUBSCRIBES_WHILE_PUBLISHED = true,
    REFUSE_SUBSCRIBE = true,
    REFUSE_PUBLISH = false,
    REFRESH_ON_RELEASE = true,
  ).*
}

// expect: violation
module origin_sessions_without_release_refresh {
  import origin_sessions(
    SESSIONS = Set("a", "b"),
    PEER_SUBSCRIBES_WHILE_PUBLISHED = true,
    REFUSE_SUBSCRIBE = true,
    REFUSE_PUBLISH = true,
    REFRESH_ON_RELEASE = false,
  ).*
}

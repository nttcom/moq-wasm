// A model of one track's entry in the relay's directory
// (services/relay/src/modules/directory/track.rs, publisher_search.rs and
// directory.rs) and the sequences that change it: control_plane/sequences/subscribe.rs,
// subscribe/track_creation_task.rs and subscribe/pending_producer_task.rs,
// publish.rs, publish_namespace.rs (`join_tracks_wanting_publishers` and
// `join_tracks_wanting_publisher_relays`), unsubscribe.rs,
// upstream_publish_done.rs, session_workers/session_cleanup.rs and
// control_plane/upstream_publisher_resolver.rs.
//
// Publishers announce the track's namespace, PUBLISH the track and answer
// the relay's upstream SUBSCRIBEs; subscribers SUBSCRIBE and UNSUBSCRIBE.
// An upstream SUBSCRIBE left unanswered for `PATIENCE` becomes overdue: it
// still brings its producer and keeps whoever waits waiting, but other
// publishers are looked up and it keeps no relay consumer served.
// Each session handles its requests one at a time, every creation of the
// track runs in its own `TrackCreationTask` and every upstream SUBSCRIBE in
// its own `PendingProducerTask`. Each action is one step between two awaits:
// one directory operation, which holds the DashMap entry of the track, or a
// message exchange with a peer.
//
// A session in RELAYS is a remote relay (`SessionPeer::Relay`); the others
// are clients. The model is this relay's view: a remote relay is a session
// whose requests arrive in any order, standing for whatever its own clients
// do. Each relay dials the sessions it sends requests on
// (`InterRelayConnectionManager`), so a remote relay holds one session that
// publishes to this relay and another that subscribes from it, and a name in
// both PUBLISHERS and SUBSCRIBERS is those two sessions. As a publisher it
// is listed in the route registry while announced, may forward its
// PUBLISH_NAMESPACE (joining the tracks wanting relays), answers the upstream
// SUBSCRIBEs from its own clients (so with OK or an error) and may PUBLISH
// the track to this relay too (`notify_remote_subscribers`); its session, once
// closed, is not dialled again. As a subscriber it SUBSCRIBEs and UNSUBSCRIBEs
// at any time, as its clients come and go.
//
// A publisher lookup is also started for whoever still waits, after a lost
// publisher, an overdue SUBSCRIBE, a failed one or an earlier lookup
// (`PublisherSearch::decide` and `LostTrackLookupJob`).
//
// FETCH, SUBSCRIBE_UPDATE, the Forward State, the cache, the track route in
// the route registry, malformed tracks, the draining of the relay
// (`begin_draining`), the streams a PUBLISH_DONE counts (upstream_drain.qnt)
// and SUBSCRIBE timeouts are left out. So is the
// rule of a publisher's connection that its PUBLISH and the relay's SUBSCRIBE
// of one track never both hold it (draft-18 §5.1, moqt `TrackSubscriptions`).
// The model lets them meet in any order, so it covers every order moqt
// allows. A SUBSCRIBE that moqt withdraws for the PUBLISH, or that the
// publisher refuses with DUPLICATE_SUBSCRIPTION as its PUBLISH is Pending,
// ends once the relay handled the PUBLISH, or at the latest after
// `PUBLISH_HANDOFF_TIMEOUT` (`UpstreamSubscribe::TakenByPublish`): it is
// the model's SUBSCRIBE left unanswered until then and then refused.
//
// Simulate: npx @informalsystems/quint run --main relay_track --invariant safety track.qnt
// Check every run up to N steps (Apalache, Java 21+):
//   npx @informalsystems/quint verify --main relay_track --invariant safety --max-steps N track.qnt
//
// Model-based test: mbt.sh replays traces of the instances marked `// mbt:`
// on the relay (directory/track/model_based_tests.rs), whose sequences the
// test stops where each action begins (`TrackStep`). Not covered:
// - `UpstreamSubscribe::TakenByPublish`: the test's publisher refuses with
//   DUPLICATE_SUBSCRIPTION only once the relay handled its PUBLISH.
// - Another task's step inside an action that is several operations in the
//   code, such as `end_upstream_subscribe` and `pending_producer_ended` in
//   `finish`, or the egress runner's readiness and SUBSCRIBE_OK in `accept`.
module track {
  const PUBLISHERS: Set[str]
  const SUBSCRIBERS: Set[str]
  // The sessions of remote relays, among the publishers and subscribers.
  const RELAYS: Set[str]
  // `UPSTREAM_ATTEMPTS` in subscribe.rs.
  pure val UPSTREAM_ATTEMPTS = 3
  // `MAX_LOOKUPS` in publisher_search.rs.
  pure val MAX_LOOKUPS = 3

  // The track's `CreationState`, a watch channel per track entry.
  type Creation = Creating | Created | Failed

  type Initiator = BySubscriber | ByPublisher

  // An upstream subscription: the publisher and the relay's Request ID.
  type Upstream = { pub: str, request: int }

  // The PUBLISH_DONE of a producer's subscription.
  type ProducerEnd =
    | NoEnd
    | Held      // `Producer::held_end`
    | Draining  // drained; the publisher's worker ends the producer next

  type Producer = { pub: str, request: int, initiator: Initiator, end: ProducerEnd }

  // `Reservations`.
  type Reservations = { client: int, relay: int }

  // `Option<Round>`, `active` when there is one: `owes` is `owes_lookup`,
  // `sends` `sent`, `asked` the publishers in
  // `asked` (SUBSCRIBE timeouts are left out). Not in the code: `sent`, the publishers the round's
  // lookups sent a SUBSCRIBE, and `repeated`, one of them a second time on a
  // track whose publisher was not lost.
  type Round = {
    active: bool, owes: bool, sends: str -> int, asked: Set[str], sent: Set[str], repeated: bool,
  }

  // `Track`; `live` is false while the directory has no entry for the key.
  type Track = {
    live: bool,
    gen: int,
    producers: Set[Producer],
    consumers: Set[str],
    pending: int,              // `PublisherSearch::attempts`
    // Those of `pending` that can bring a client producer: creators and
    // tasks of client publishers.
    pendingClient: int,
    subscribing: Set[str],     // `subscribing`
    lastProducerEnd: bool,     // `last_producer_end.is_some()`
    publisherLost: bool,       // whether it `is_publisher_lost`
    clientRound: Round,        // `PublisherSearch::client_round`
    relayRound: Round,         // `PublisherSearch::relay_round`
    reservations: Reservations,
  }

  // A SUBSCRIBE's progress through `Subscribe`. Every phase but Idle and
  // Subscribed holds a `TrackReservation` on the entry `gen`.
  type SubPhase =
    | Idle
    | Waiting      // waits for the creation of the entry
    | WaitEnded    // the creation wait ended; the worker resumes next
    | Registering  // found the track fed; registers its consumer next
    | Accepting    // consumer registered; starts the egress and answers OK next
    | Subscribed   // answered SUBSCRIBE_OK, not told PUBLISH_DONE

  // `client` while `Waiting`: the wait is for a client producer
  // (`PublisherSearch::client_producer`), not for the creation. `covered` is
  // not in the code: a client lookup was under way when this SUBSCRIBE began
  // to wait or started since, or the track had a producer since.
  type Sub = { phase: SubPhase, gen: int, attempts: int, client: bool, covered: bool }

  // A `TrackCreationTask`'s progress. It outlives the SUBSCRIBE that started
  // it, which waits like any other.
  type CreatorPhase =
    | Resolving    // resolves the publishers next
    | Dispatching  // resolved `found`; sends the upstream SUBSCRIBEs next

  // `relay`: the lookup asks as for a relay.
  type Creator = { gen: int, relay: bool, phase: CreatorPhase, found: Set[str] }

  // A `PendingProducerTask`'s progress.
  type TaskPhase =
    | Begin        // `begin_upstream_subscribe` next
    | Subscribing  // SUBSCRIBE sent to the publisher
    | Answered     // SUBSCRIBE_OK received
    | Ingesting    // the track takes the publisher; `start_ingest` next
    | Joined       // producer added; `end_if_publisher_gone` next

  // `overdue` is that of the task's attempt.
  type Task = { id: int, gen: int, pub: str, phase: TaskPhase, overdue: bool }

  type State = {
    track: Track,
    creations: int -> Creation,
    // `PublisherSearch::client_producer` of each entry, which a relay's SUBSCRIBE waits
    // on while only relays feed the track.
    clientCreations: int -> Creation,
    nextGen: int,
    nextId: int,
    subs: str -> Sub,
    creators: Set[Creator],
    tasks: Set[Task],
    // Publisher sessions in the session repository.
    connected: Set[str],
    // Publishers that left the repository and whose `remove_session` is next.
    cleaningUp: Set[str],
    announced: Set[str],
    // Answered PUBLISH_NAMESPACE_OK; `join_tracks_wanting_publishers` next.
    joining: Set[str],
    // Sent PUBLISH; the relay registers the producer next.
    publishing: Set[str],
    // The subscriptions each publisher serves the relay.
    alive: Set[Upstream],
  }

  var st: State

  pure val noRound: Round =
    { active: false, owes: false, sends: PUBLISHERS.mapBy(p => 0), asked: Set(), sent: Set(),
      repeated: false }

  pure val noTrack: Track = {
    live: false, gen: -1, producers: Set(), consumers: Set(), pending: 0, pendingClient: 0,
    subscribing: Set(), lastProducerEnd: false, publisherLost: false,
    clientRound: noRound,
    relayRound: noRound,
    reservations: { client: 0, relay: 0 },
  }

  pure val idleSub: Sub = { phase: Idle, gen: -1, attempts: 0, client: false, covered: false }

  action init = st' = {
    track: noTrack,
    creations: Map(),
    clientCreations: Map(),
    nextGen: 0,
    nextId: 0,
    subs: SUBSCRIBERS.mapBy(_ => idleSub),
    creators: Set(),
    tasks: Set(),
    connected: PUBLISHERS,
    cleaningUp: Set(),
    announced: Set(),
    joining: Set(),
    publishing: Set(),
    alive: Set(),
  }

  // --- Track helpers -----------------------------------------------------

  pure def isLive(t: Track, g: int): bool = t.live and t.gen == g

  pure def feeders(t: Track): Set[str] = t.producers.map(p => p.pub)

  pure def upstreamOf(p: Producer): Upstream = { pub: p.pub, request: p.request }

  pure def isRelay(session: str): bool = RELAYS.contains(session)

  pure def max0(n: int): int = if (n < 0) 0 else n

  // `Track::downstream_remains`.
  pure def downstreamRemains(t: Track): bool =
    t.consumers != Set() or t.reservations.client + t.reservations.relay > 0

  // `Track::client_remains`.
  pure def clientRemains(t: Track): bool =
    t.consumers.exists(x => not(isRelay(x))) or t.reservations.client > 0

  // `Track::wants`: a relay publisher only while a client watches the track.
  pure def wants(t: Track, publisher: str): bool =
    if (isRelay(publisher)) clientRemains(t) else downstreamRemains(t)

  // `Track::reserve` and `Track::release_reservation`.
  pure def reserve(t: Track, x: str, n: int): Track =
    val r = t.reservations
    {
      ...t,
      reservations:
        if (isRelay(x)) { ...r, relay: max0(r.relay + n) } else { ...r, client: max0(r.client + n) },
    }

  // `Track::takes`.
  pure def takes(state: State, publisher: str): bool =
    val t = state.track
    val isFirstCreation = state.creations.get(t.gen) == Creating and not(t.lastProducerEnd)
    not(feeders(t).contains(publisher)) and ((isFirstCreation and not(isRelay(publisher))) or wants(t, publisher))

  // The client SUBSCRIBEs waiting for entry `g` are covered.
  pure def cover(state: State, g: int): State =
    { ...state, subs: state.subs.keys().mapBy(x =>
        val sub = state.subs.get(x)
        if (sub.phase == Waiting and sub.gen == g and not(sub.client)) { ...sub, covered: true }
        else sub) }

  pure def markCreated(state: State): State =
    if (state.creations.get(state.track.gen) == Creating)
      cover({ ...state, creations: state.creations.set(state.track.gen, Created) }, state.track.gen)
    else state

  // `Track::has_client_producer`.
  pure def hasClientProducer(t: Track): bool = t.producers.exists(p => not(isRelay(p.pub)))

  // The end of the wait for a client producer, if one is on.
  pure def settleClient(state: State, g: int, end: Creation): State =
    if (state.clientCreations.keys().contains(g) and state.clientCreations.get(g) == Creating)
      { ...state, clientCreations: state.clientCreations.set(g, end) }
    else state

  // A client producer joined the live track.
  pure def clientJoined(state: State, publisher: str): State =
    if (isRelay(publisher)) state else settleClient(state, state.track.gen, Created)

  pure def overdueTasks(state: State): Set[Task] =
    state.tasks.filter(t => t.overdue and isLive(state.track, t.gen))

  // The attempts of the live track that are not overdue, and those of them
  // that can bring a client producer.
  pure def fresh(state: State): int = state.track.pending - overdueTasks(state).size()

  pure def freshClient(state: State): int =
    state.track.pendingClient - overdueTasks(state).filter(t => not(isRelay(t.pub))).size()

  // `Track::serves_relay_consumers`: a client producer feeds the track or an
  // attempt is not overdue.
  pure def servesRelayConsumers(state: State): bool =
    hasClientProducer(state.track) or fresh(state) > 0

  // `InMemoryLocalPubSubDirectory::end_relay_consumers`: ends the relay
  // consumers of a track that no client producer feeds and no attempt that is
  // not overdue can; client consumers stay.
  pure def endRelayConsumers(state: State): State =
    val t = state.track
    if (not(t.live) or servesRelayConsumers(state)) state
    else
      val ended = t.consumers.filter(x => isRelay(x))
      {
        ...state,
        track: { ...t, consumers: t.consumers.exclude(ended) },
        subs: state.subs.keys().mapBy(x =>
          val sub = state.subs.get(x)
          if (sub.phase == Subscribed and sub.gen == t.gen and ended.contains(x)) idleSub
          else sub),
      }

  // Removes the entry and ends its consumers with PUBLISH_DONE
  // (`end_downstream_subscriptions`).
  pure def endTrack(state: State): State =
    val t = state.track
    {
      ...state,
      track: noTrack,
      subs: state.subs.keys().mapBy(x =>
        val sub = state.subs.get(x)
        if (sub.phase == Subscribed and sub.gen == t.gen and t.consumers.contains(x)) idleSub
        else sub),
    }

  pure def lookupUnderWay(state: State, relay: bool): bool =
    state.creators.exists(c => c.gen == state.track.gen and c.relay == relay)

  pure val newRound: Round = { ...noRound, active: true }

  // `PublisherSearch::ask_again`, for a client lookup about to start.
  pure def askAgain(state: State): Round =
    val t = state.track
    val round = t.clientRound
    val asking = state.tasks.exists(task => task.gen == t.gen)
    if (t.publisherLost and round.active and not(asking))
      { ...round, asked: round.asked.filter(p => round.sends.get(p) >= MAX_LOOKUPS) }
    else round

  // `PublisherSearch::start_lookup` on the live track, whose attempt is
  // pending until it dispatched.
  pure def startCreator(state: State, relay: bool): State =
    val t = state.track
    val started = {
      ...state,
      track: {
        ...t,
        pending: t.pending + 1,
        pendingClient: t.pendingClient + 1,
        clientRound: if (relay) t.clientRound else { ...askAgain(state), owes: false },
        relayRound: if (relay) { ...t.relayRound, owes: false } else t.relayRound,
      },
      creators: state.creators.union(Set({ gen: t.gen, relay: relay, phase: Resolving, found: Set() })),
    }
    if (relay) started else cover(started, t.gen)

  // The round of a SUBSCRIBE that has to wait (`PublisherSearch::arrive`);
  // `joins` when one of its kind already does.
  pure def arrivalRound(state: State, relay: bool, joins: bool): Round =
    val current = if (relay) state.track.relayRound else state.track.clientRound
    val shares = joins and current.active
    val round = if (shares) current else newRound
    val covered = lookupUnderWay(state, relay)
      or (shares and relay and lookupUnderWay(state, false))
    { ...round, owes: round.owes or not(covered) }

  // The lookup `PublisherSearch::decide` starts, if one is owed.
  pure def lookUpOwed(state: State): State =
    val t = state.track
    val g = t.gen
    if (t.producers == Set() and clientRemains(t) and t.clientRound.owes and fresh(state) == 0)
      startCreator(state, false)
    else if (t.reservations.relay > 0 and state.clientCreations.keys().contains(g)
        and state.clientCreations.get(g) == Creating and freshClient(state) == 0
        and t.relayRound.owes)
      startCreator(state, true)
    else state

  // `PublisherSearch::decide` on the live track.
  pure def decide(state: State): State =
    val g = state.track.gen
    val looked = lookUpOwed(state)
    val settled = if (looked.track.pendingClient == 0) settleClient(looked, g, Failed) else looked
    val t = settled.track
    if (t.producers != Set() or t.pending > 0)
      endRelayConsumers(settled)
    else
      val failed =
        if (settled.creations.get(g) == Creating)
          { ...settled, creations: settled.creations.set(g, Failed) }
        else settled
      if (t.lastProducerEnd) endTrack(failed) else { ...failed, track: noTrack }

  // `last_producer_left`, with the wait it starts. `lost`: the producer's
  // publisher was lost.
  pure def lastProducerLeft(state: State, lost: bool): State =
    val t = state.track
    val noted = {
      ...state,
      track: {
        ...t,
        lastProducerEnd: true,
        publisherLost: lost,
        clientRound: if (lost) { ...newRound, owes: true } else noRound,
      },
    }
    val decided = decide(noted)
    // A track that ends at once keeps `Created`.
    if (not(decided.track.live)) decided
    else { ...decided, creations: decided.creations.set(t.gen, Creating) }

  // `InMemoryLocalPubSubDirectory::end_publisher_subscription`.
  pure def endPublisherSubscription(state: State, publisher: str, lost: bool): State =
    val t = state.track
    if (not(t.live) or not(feeders(t).contains(publisher))) state
    else
      val left = { ...state, track: { ...t, producers: t.producers.filter(p => p.pub != publisher) } }
      if (left.track.producers != Set()) endRelayConsumers(left)
      else lastProducerLeft(left, lost)

  // `Track::pass_held_ends`: each held end drains. A publisher that left has
  // no worker to end its producer; `cleanUp` does.
  pure def passHeldEnds(state: State): State =
    val t = state.track
    if (not(t.live) or t.reservations.client + t.reservations.relay > 0) state
    else
      val passed = t.producers.map(p =>
        if (p.end != Held) p
        else { ...p, end: if (state.connected.contains(p.pub)) Draining else NoEnd })
      { ...state, track: { ...t, producers: passed } }

  // `PublisherSearch::owe_lookups`.
  pure def oweLookups(state: State, publisher: str): State =
    val t = state.track
    { ...state, track: {
        ...t,
        clientRound: { ...t.clientRound, owes: t.clientRound.active },
        relayRound:
          if (isRelay(publisher)) t.relayRound
          else { ...t.relayRound, owes: t.relayRound.active },
    } }

  // The end of a publisher's attempt: the rounds there are asked it.
  pure def asked(round: Round, publisher: str): Round =
    if (round.active) { ...round, asked: round.asked.union(Set(publisher)) } else round

  pure def answered(state: State, publisher: str): State =
    val t = state.track
    { ...state, track: {
        ...t,
        clientRound: asked(t.clientRound, publisher),
        relayRound: asked(t.relayRound, publisher),
    } }

  // `InMemoryLocalPubSubDirectory::pending_producer_ended`, of an attempt
  // already out of `tasks` or `creators`; `publisher` is "lookup" for the latter.
  pure def pendingProducerEnded(state: State, g: int, publisher: str): State =
    val t = state.track
    if (not(isLive(t, g))) state
    else
      val pendingClient = if (isRelay(publisher)) t.pendingClient else max0(t.pendingClient - 1)
      val ended = { ...state, track: { ...t, pending: max0(t.pending - 1), pendingClient: pendingClient } }
      decide(if (publisher == "lookup") ended
             else oweLookups(answered(ended, publisher), publisher))

  // `release_unwanted_producers`: releases the upstream subscriptions the
  // track no longer wants and removes the track when no producer is left,
  // unless its remaining subscribers wait for an upstream SUBSCRIBE in flight.
  pure def releaseUnwanted(state: State): State =
    val t = state.track
    val downstream = downstreamRemains(t)
    val client = clientRemains(t)
    val hadProducers = t.producers != Set()
    val released =
      if (client) Set()
      else t.producers.filter(p =>
        p.initiator == BySubscriber and (not(downstream) or isRelay(p.pub)))
    val left = { ...t, producers: t.producers.exclude(released) }
    val removed = { ...state, track: left, alive: state.alive.exclude(released.map(upstreamOf)) }
    if (left.producers != Set()) removed
    else if (not(downstream)) endTrack(removed)
    else if (hadProducers) lastProducerLeft(removed, true)
    else removed

  pure def giveBackReservation(state: State, g: int, x: str): State =
    val t = state.track
    if (isLive(t, g)) releaseUnwanted({ ...state, track: reserve(t, x, -1) }) else state

  // `TrackReservation::release`: gives subscriber `x`'s reservation back,
  // releases the upstream subscriptions the track no longer wants and passes
  // the held ends on.
  pure def releaseReservation(state: State, g: int, x: str): State =
    passHeldEnds(giveBackReservation(state, g, x))

  // `track_or_begin_creation` for subscriber `x`.
  pure def lookup(state: State, x: str, attempts: int): State =
    val t = state.track
    if (not(t.live))
      val g = state.nextGen
      startCreator({
        ...state,
        track: reserve({ ...noTrack, live: true, gen: g,
          clientRound: if (isRelay(x)) noRound else { ...noRound, active: true },
          relayRound: if (isRelay(x)) { ...noRound, active: true } else noRound,
        }, x, 1),
        creations: state.creations.put(g, Creating),
        clientCreations:
          if (isRelay(x)) state.clientCreations.put(g, Creating) else state.clientCreations,
        nextGen: g + 1,
        subs: state.subs.set(x,
          { phase: Waiting, gen: g, attempts: attempts, client: isRelay(x), covered: false }),
      }, isRelay(x))
    else
      val reserved = { ...state, track: reserve(t, x, 1) }
      if (isRelay(x) and not(hasClientProducer(t)))
        val joins = t.reservations.relay > 0 and state.clientCreations.keys().contains(t.gen)
          and state.clientCreations.get(t.gen) == Creating
        val awaiting = {
          ...reserved,
          track: { ...reserved.track, relayRound: arrivalRound(state, true, joins) },
          clientCreations: state.clientCreations.put(t.gen, Creating),
          subs: state.subs.set(x,
            { phase: Waiting, gen: t.gen, attempts: attempts, client: true, covered: false }),
        }
        if (freshClient(state) == 0) startCreator(awaiting, true) else awaiting
      else if (t.producers == Set())
        // Every attempt here matches exactly, so all of them count.
        val awaiting = {
          ...reserved,
          track: { ...reserved.track, clientRound: arrivalRound(state, false, clientRemains(t)) },
          subs: state.subs.set(x, {
            phase: Waiting, gen: t.gen, attempts: attempts, client: false,
            covered: lookupUnderWay(state, false),
          }),
        }
        if (fresh(state) == 0) startCreator(awaiting, false) else awaiting
      else
        { ...reserved, subs: state.subs.set(x,
            { phase: Registering, gen: t.gen, attempts: attempts, client: false, covered: false }) }

  // `Acceptance::UpstreamGone`: the reservation goes, and the SUBSCRIBE
  // looks the track up again or gives up with SUBSCRIBE_ERROR.
  pure def upstreamGone(state: State, x: str): State =
    val sub = state.subs.get(x)
    val released = releaseReservation(state, sub.gen, x)
    if (sub.attempts + 1 < UPSTREAM_ATTEMPTS) lookup(released, x, sub.attempts + 1)
    else { ...released, subs: released.subs.set(x, idleSub) }

  // `subscribe_publishers`, which starts nothing for an entry that is gone.
  pure def spawnTasks(state: State, g: int, publishers: Set[str]): State =
    val t = state.track
    if (not(isLive(t, g))) state
    else {
      ...state,
      track: {
        ...t,
        pending: t.pending + publishers.size(),
        pendingClient: t.pendingClient + publishers.filter(p => not(isRelay(p))).size(),
      },
      tasks: state.tasks.union(
        publishers.map(p => { id: state.nextId, gen: g, pub: p, phase: Begin, overdue: false })),
      nextId: state.nextId + 1,
    }

  // `end_downstream_subscription` of consumer `x` without an end, then the
  // UNSUBSCRIBEs of the upstream subscriptions it released (`releaseUnwanted`);
  // nothing when `x` is no consumer of the live track.
  pure def removeConsumer(state: State, x: str): State =
    val t = state.track
    if (not(t.live) or not(t.consumers.contains(x))) state
    else releaseUnwanted({ ...state, track: { ...t, consumers: t.consumers.exclude(Set(x)) } })

  // --- SUBSCRIBE / UNSUBSCRIBE -------------------------------------------

  action subscribe(x: str): bool = all {
    st.subs.get(x).phase == Idle,
    st' = lookup(st, x, 0),
  }

  // `receiver.wait_for(..)`: a failed creation answers SUBSCRIBE_ERROR; any
  // other end hands the wait back to `resume`.
  action wait(x: str): bool = all {
    val sub = st.subs.get(x)
    val creation = if (sub.client) st.clientCreations.get(sub.gen) else st.creations.get(sub.gen)
    val live = isLive(st.track, sub.gen)
    all {
      sub.phase == Waiting,
      creation != Creating or not(live),
      // A failed wait for a client producer leaves the entry, so the
      // reservation has to go back.
      val released = releaseReservation(st, sub.gen, x)
      st' =
        if (creation == Failed) { ...released, subs: released.subs.set(x, idleSub) }
        else { ...st, subs: st.subs.set(x, { ...sub, phase: WaitEnded }) },
    },
  }

  // UNSUBSCRIBE, or the end of the session, before the wait resumed
  // (`PendingSubscribe::cancel`).
  action cancel(x: str): bool = all {
    val sub = st.subs.get(x)
    all {
      Set(Waiting, WaitEnded).contains(sub.phase),
      val released = releaseReservation(st, sub.gen, x)
      st' = { ...released, subs: released.subs.set(x, idleSub) },
    },
  }

  // `Subscribe::resume` after the creation wait: register on the track, or
  // look it up again before releasing the old reservation, so a track kept
  // for an in-flight upstream SUBSCRIBE is not removed.
  action resume(x: str): bool = all {
    val sub = st.subs.get(x)
    all {
      sub.phase == WaitEnded,
      st' =
        if (isLive(st.track, sub.gen) and st.track.producers != Set()
            and (not(isRelay(x)) or hasClientProducer(st.track)))
          { ...st, subs: st.subs.set(x, { ...sub, phase: Registering }) }
        else releaseReservation(lookup(st, x, sub.attempts), sub.gen, x),
    },
  }

  // `register_downstream_subscription`.
  action register(x: str): bool = all {
    val sub = st.subs.get(x)
    all {
      sub.phase == Registering,
      st' =
        if (isLive(st.track, sub.gen) and not(isRelay(x) and not(servesRelayConsumers(st))))
          {
            ...st,
            track: { ...st.track, consumers: st.track.consumers.union(Set(x)) },
            subs: st.subs.set(x, { ...sub, phase: Accepting }),
          }
        else upstreamGone(st, x),
    },
  }

  // `start_egress`, the egress runner's readiness and SUBSCRIBE_OK; then the
  // reservation is released on every acceptance.
  action accept(x: str): bool = all {
    val sub = st.subs.get(x)
    all {
      sub.phase == Accepting,
      val answered = isLive(st.track, sub.gen) and st.track.consumers.contains(x)
      val released = releaseReservation(st, sub.gen, x)
      st' =
        if (not(answered)) upstreamGone(st, x)
        else if (isLive(released.track, sub.gen) and released.track.consumers.contains(x))
          {
            ...released,
            subs: released.subs.set(x, { ...sub, phase: Subscribed }),
          }
        else { ...released, subs: released.subs.set(x, idleSub) },
    },
  }

  action unsubscribe(x: str): bool = all {
    st.subs.get(x).phase == Subscribed,
    val removed = removeConsumer(st, x)
    st' = { ...removed, subs: removed.subs.set(x, idleSub) },
  }

  // A SUBSCRIBE that found the track fed is answered SUBSCRIBE_ERROR before
  // registering (`handler.understands` refuses the track properties), or,
  // registered, its egress cannot start or its SUBSCRIBE_OK cannot be sent
  // and `remove_downstream_subscription` removes its consumer. Then
  // `TrackReservation::release` releases the reservation and the upstream
  // subscriptions the track no longer wants.
  action refuse(x: str): bool = all {
    val sub = st.subs.get(x)
    all {
      Set(Registering, Accepting).contains(sub.phase),
      val released =
        if (sub.phase == Registering) releaseReservation(st, sub.gen, x)
        else releaseReservation(removeConsumer(st, x), sub.gen, x)
      st' = { ...released, subs: released.subs.set(x, idleSub) },
    },
  }

  // --- Creation (`TrackCreationTask`) -------------------------------------

  // `UpstreamPublisherResolver::resolve`: the namespace's client publishers
  // and the track's client PUBLISHers (`client_publishers_of` and
  // `client_track_publishers`), and for a client the relays the route
  // registry lists too.
  action resolve(c: Creator): bool = all {
    c.phase == Resolving,
    val local = st.announced.filter(p => not(isRelay(p))).union(
      if (st.track.live)
        st.track.producers.filter(p => p.initiator == ByPublisher and not(isRelay(p.pub))).map(p => p.pub)
      else Set())
    val found = if (c.relay) local else local.union(st.announced.filter(p => isRelay(p)))
    st' = { ...st, creators: st.creators.exclude(Set(c)).union(Set({ ...c, phase: Dispatching, found: found })) },
  }

  // The lookup's round sends `found` a SUBSCRIBE.
  pure def send(state: State, round: Round, found: Set[str]): Round =
    { ...round,
      sends: round.sends.keys().mapBy(p => round.sends.get(p) + (if (found.contains(p)) 1 else 0)),
      sent: round.sent.union(found),
      repeated: round.repeated or
        (not(state.track.publisherLost) and round.sent.intersect(found) != Set()),
    }

  // `PublisherSearch::ask`, for the round the creator looks up for.
  action dispatch(c: Creator): bool = all {
    c.phase == Dispatching,
    val done = { ...st, creators: st.creators.exclude(Set(c)) }
    val t = st.track
    val round = if (c.relay) t.relayRound else t.clientRound
    val live = isLive(t, c.gen)
    val asking = st.tasks.filter(task => task.gen == c.gen).map(task => task.pub)
    val found = if (live) c.found.exclude(asking.union(round.asked)) else c.found
    val sent =
      if (not(live)) done
      else { ...done, track: { ...t,
        clientRound: if (c.relay) t.clientRound else send(st, round, found),
        relayRound: if (c.relay) send(st, round, found) else t.relayRound,
      } }
    val spawned = if (found == Set()) sent else spawnTasks(sent, c.gen, found)
    // The creator stands for a lookup that can bring a client producer.
    st' = pendingProducerEnded(spawned, c.gen, "lookup"),
  }

  // --- Upstream SUBSCRIBE (`PendingProducerTask`) ------------------------

  pure def withTask(state: State, t: Task, phase: TaskPhase): State =
    { ...state, tasks: state.tasks.exclude(Set(t)).union(Set({ ...t, phase: phase })) }

  // The task ends: `end_upstream_subscribe` when it had begun, then
  // `pending_producer_ended`.
  pure def finish(state: State, t: Task, begun: bool): State =
    val track = state.track
    val ended =
      if (begun and isLive(track, t.gen))
        { ...state, track: { ...track, subscribing: track.subscribing.exclude(Set(t.pub)) } }
      else state
    pendingProducerEnded({ ...ended, tasks: ended.tasks.exclude(Set(t)) }, t.gen, t.pub)

  pure def unsubscribeUpstream(state: State, t: Task): State =
    { ...state, alive: state.alive.exclude(Set({ pub: t.pub, request: t.id })) }

  // `session_of` (a relay whose session closed is not reached), then
  // `begin_upstream_subscribe`.
  action taskBegin(t: Task): bool = all {
    t.phase == Begin,
    val track = st.track
    val reached = not(isRelay(t.pub)) or st.connected.contains(t.pub)
    st' =
      if (not(reached)) finish(st, t, false)
      else if (isLive(track, t.gen) and not(feeders(track).contains(t.pub)) and not(track.subscribing.contains(t.pub)))
        withTask({ ...st, track: { ...track, subscribing: track.subscribing.union(Set(t.pub)) } }, t, Subscribing)
      else finish(st, t, false),
  }

  // `PATIENCE` passed since the SUBSCRIBE began (`attempt_overdue`).
  action taskOverdue(t: Task): bool = all {
    t.phase != Begin,
    not(t.overdue),
    isLive(st.track, t.gen),
    val flagged = { ...st, tasks: st.tasks.exclude(Set(t)).union(Set({ ...t, overdue: true })) }
    st' = decide(oweLookups(flagged, t.pub)),
  }

  // The publisher answers SUBSCRIBE_OK or SUBSCRIBE_ERROR; a session that
  // left answers nothing and the SUBSCRIBE fails.
  action taskAnswer(t: Task): bool = all {
    t.phase == Subscribing,
    nondet accepted = oneOf(Set(true, false))
    st' =
      if (accepted and st.connected.contains(t.pub))
        withTask({ ...st, alive: st.alive.union(Set({ pub: t.pub, request: t.id })) }, t, Answered)
      else finish(st, t, true),
  }

  // `track_takes_publisher`.
  action taskAdmit(t: Task): bool = all {
    t.phase == Answered,
    st' =
      if (not(isLive(st.track, t.gen) and takes(st, t.pub)))
        finish(unsubscribeUpstream(st, t), t, true)
      else withTask(st, t, Ingesting),
  }

  // `start_ingest`, then `add_upstream_subscription_to_track`. A subscription
  // no longer in `alive` was ended by a PUBLISH_DONE meanwhile
  // (`Track::upstream_subscription_ended`), so its producer joins holding
  // that end.
  action taskIngest(t: Task): bool = all {
    t.phase == Ingesting,
    st' =
      if (not(st.connected.contains(t.pub))) finish(st, t, true)
      else if (isLive(st.track, t.gen) and takes(st, t.pub))
        val end = if (st.alive.contains({ pub: t.pub, request: t.id })) NoEnd else Held
        val producer = { pub: t.pub, request: t.id, initiator: BySubscriber, end: end }
        val added = { ...st, track: { ...st.track, producers: st.track.producers.union(Set(producer)) } }
        withTask(passHeldEnds(clientJoined(markCreated(added), t.pub)), t, Joined)
      else finish(unsubscribeUpstream(st, t), t, true),
  }

  // `end_if_publisher_gone`.
  action taskCheckGone(t: Task): bool = all {
    t.phase == Joined,
    val track = st.track
    val gone = not(st.connected.contains(t.pub))
    val ownProducer = track.live and track.producers.exists(pr => pr.pub == t.pub and pr.request == t.id)
    st' =
      if (gone and ownProducer) finish(endPublisherSubscription(st, t.pub, true), t, true)
      else finish(st, t, true),
  }

  // --- Publishers --------------------------------------------------------

  // PUBLISH_NAMESPACE: the directory records it, then the route and the OK.
  // A relay is in the route registry once its client announced; its
  // PUBLISH_NAMESPACE reaches this relay only when this relay subscribed to
  // the namespace there.
  action announce(p: str): bool = all {
    st.connected.contains(p),
    not(st.announced.contains(p)),
    not(st.joining.contains(p)),
    nondet forwarded = oneOf(Set(true, false))
    st' = {
      ...st,
      announced: st.announced.union(Set(p)),
      joining: if (forwarded or not(isRelay(p))) st.joining.union(Set(p)) else st.joining,
    },
  }

  // `join_tracks_wanting_publishers` for a client, which subscribes it;
  // `join_tracks_wanting_publisher_relays` for a relay, which subscribes
  // every relay the route registry lists. Both read
  // `tracks_wanting_publisher`, then call `subscribe_publishers`.
  action join(p: str): bool = all {
    st.joining.contains(p),
    val track = st.track
    val joined = { ...st, joining: st.joining.exclude(Set(p)) }
    val relays = st.announced.filter(r => isRelay(r))
    st' =
      if (not(track.live) or not(wants(track, p))) joined
      else if (not(isRelay(p)))
        if (feeders(track).contains(p)) joined else spawnTasks(joined, track.gen, Set(p))
      else if (relays == Set()) joined
      else spawnTasks(joined, track.gen, relays),
  }

  action unannounce(p: str): bool = all {
    st.connected.contains(p),
    st.announced.contains(p),
    not(st.joining.contains(p)),
    st' = { ...st, announced: st.announced.exclude(Set(p)) },
  }

  action publish(p: str): bool = all {
    st.connected.contains(p),
    not(st.publishing.contains(p)),
    not(st.track.producers.exists(pr => pr.pub == p and pr.initiator == ByPublisher and pr.end != Draining)),
    st' = { ...st, publishing: st.publishing.union(Set(p)) },
  }

  // `start_ingest`, then `register_published_subscription`: the PUBLISH's
  // producer replaces the publisher's earlier one of either initiator, which
  // is unsubscribed.
  action publishRegister(p: str): bool = all {
    st.publishing.contains(p),
    val done = { ...st, publishing: st.publishing.exclude(Set(p)) }
    st' =
      if (not(st.connected.contains(p))) done
      else
        val t = if (done.track.live) done.track else { ...noTrack, live: true, gen: done.nextGen }
        val replaced = t.producers.filter(pr => pr.pub == p)
        val producer = { pub: p, request: done.nextId, initiator: ByPublisher, end: NoEnd }
        val registered = {
          ...done,
          track: { ...t, producers: t.producers.exclude(replaced).union(Set(producer)) },
          creations: if (done.track.live) done.creations else done.creations.put(t.gen, Created),
          nextGen: if (done.track.live) done.nextGen else done.nextGen + 1,
          nextId: done.nextId + 1,
          alive: done.alive.exclude(replaced.map(upstreamOf)).union(Set(upstreamOf(producer))),
        }
        clientJoined(markCreated(registered), p),
  }

  // The publisher sends PUBLISH_DONE for one of its subscriptions; the relay
  // drains the producer it feeds (`drain_upstream_subscription`).
  action publishDone(p: str): bool = all {
    st.connected.contains(p),
    val own = st.alive.filter(u => u.pub == p)
    all {
      own != Set(),
      nondet u = oneOf(own)
      val producers = st.track.producers.map(pr => if (upstreamOf(pr) == u) { ...pr, end: Draining } else pr)
      st' = { ...st, alive: st.alive.exclude(Set(u)), track: { ...st.track, producers: producers } },
    },
  }

  // The publisher's worker handles `UpstreamSubscriptionDrained`
  // (`UpstreamPublishDone::finish`, `end_upstream_subscription`). The event of
  // a producer released or replaced meanwhile ends nothing and is left out.
  action endDrained(p: str): bool = all {
    st.track.producers.exists(pr => pr.pub == p and pr.end == Draining),
    st' = endPublisherSubscription(st, p, false),
  }

  // `cleanup_session`: the session leaves the repository, ending every
  // subscription it served; its worker has exited and ends no producer ...
  action disconnect(p: str): bool = all {
    st.connected.contains(p),
    st' = {
      ...st,
      connected: st.connected.exclude(Set(p)),
      cleaningUp: st.cleaningUp.union(Set(p)),
      alive: st.alive.filter(u => u.pub != p),
      track: {
        ...st.track,
        producers: st.track.producers.map(pr =>
          if (pr.pub == p and pr.end == Draining) { ...pr, end: NoEnd } else pr),
      },
    },
  }

  // ... then `remove_session` drops it from the directory.
  action cleanUp(p: str): bool = all {
    st.cleaningUp.contains(p),
    val removed = { ...st, cleaningUp: st.cleaningUp.exclude(Set(p)), announced: st.announced.exclude(Set(p)) }
    st' = endPublisherSubscription(removed, p, true),
  }

  action build = any {
    nondet x = oneOf(SUBSCRIBERS)
    any { subscribe(x), wait(x), resume(x), register(x), accept(x) },
    nondet p = oneOf(PUBLISHERS)
    any { announce(p), join(p), publish(p), publishRegister(p), endDrained(p), cleanUp(p) },
    all {
      st.creators != Set(),
      nondet c = oneOf(st.creators)
      any { resolve(c), dispatch(c) },
    },
    all {
      st.tasks != Set(),
      nondet t = oneOf(st.tasks)
      any { taskBegin(t), taskAnswer(t), taskOverdue(t), taskAdmit(t), taskIngest(t), taskCheckGone(t) },
    },
  }

  action undo =
    nondet x = oneOf(SUBSCRIBERS)
    nondet p = oneOf(PUBLISHERS)
    any { unsubscribe(x), refuse(x), unannounce(p), publishDone(p) }

  action giveUp = any {
    nondet x = oneOf(SUBSCRIBERS) cancel(x),
    nondet p = oneOf(PUBLISHERS) disconnect(p),
  }

  action step = any { build, undo, giveUp }

  // `step` for the model-based test: what undoes the work of the other
  // actions is rare, or most random traces lose their publishers before a
  // subscriber is served.
  action traceStep = any {
    build, build, build, build, build, build,
    undo,
    any { build, build, giveUp },
  }

  // --- Properties --------------------------------------------------------

  pure val reserving = Set(Waiting, WaitEnded, Registering, Accepting)

  // Nothing is in flight: every SUBSCRIBE is answered and every task and
  // publisher request is done.
  val quiescent: bool = and {
    st.creators == Set(),
    st.tasks == Set(),
    st.joining == Set(),
    st.publishing == Set(),
    st.cleaningUp == Set(),
    st.track.producers.forall(p => p.end != Draining),
    SUBSCRIBERS.forall(x => Set(Idle, Subscribed).contains(st.subs.get(x).phase)),
  }

  // A subscriber answered SUBSCRIBE_OK and not told PUBLISH_DONE is a
  // consumer of the track.
  val subscribedIsConsumer: bool =
    SUBSCRIBERS.forall(x =>
      val sub = st.subs.get(x)
      sub.phase == Subscribed implies (isLive(st.track, sub.gen) and st.track.consumers.contains(x)))

  // An entry without a producer is being created. A SUBSCRIBE finding a
  // created entry without one would look it up again forever.
  val unfedTrackIsCreating: bool =
    (st.track.live and st.track.producers == Set()) implies st.creations.get(st.track.gen) == Creating

  // A track being created has something that will end the creation: a
  // creator that has not sent its upstream SUBSCRIBEs yet or an upstream
  // SUBSCRIBE in flight. Otherwise its consumers and the SUBSCRIBEs waiting
  // for it wait forever.
  val noStuckCreation: bool =
    (st.track.live and st.creations.get(st.track.gen) == Creating) implies or {
      st.tasks.exists(t => t.gen == st.track.gen),
      st.creators.exists(c => c.gen == st.track.gen),
    }

  // The same for the wait for a client producer: a creator or a client
  // publisher's SUBSCRIBE will end it.
  val noStuckClientWait: bool =
    (st.track.live and st.clientCreations.keys().contains(st.track.gen)
      and st.clientCreations.get(st.track.gen) == Creating) implies or {
      st.tasks.exists(t => t.gen == st.track.gen and not(isRelay(t.pub))),
      st.creators.exists(c => c.gen == st.track.gen),
    }

  // Every producer reads a subscription its publisher still serves, holds or
  // drains its end, or belongs to a publisher whose `remove_session` is next.
  val producersAreServed: bool =
    st.track.producers.forall(p =>
      st.alive.contains(upstreamOf(p)) or p.end != NoEnd or st.cleaningUp.contains(p.pub))

  // Releasing the last reservation passes every held end on.
  val heldEndsArePassed: bool =
    st.track.producers.exists(p => p.end == Held) implies
      st.track.reservations.client + st.track.reservations.relay > 0

  // With nothing in flight, every subscription a publisher serves feeds the
  // track, and a SUBSCRIBE-initiated one only while someone receives it.
  val quiescentUpstreamsAreNeeded: bool =
    quiescent implies and {
      st.alive.forall(u => st.track.live and st.track.producers.exists(p => upstreamOf(p) == u)),
      st.track.producers.forall(p => p.initiator == BySubscriber implies st.track.consumers != Set()),
    }

  // Each peer's reservation count is the number of its SUBSCRIBEs holding one.
  val reservationsMatch: bool =
    val holders = SUBSCRIBERS.filter(x =>
      val sub = st.subs.get(x)
      reserving.contains(sub.phase) and sub.gen == st.track.gen)
    st.track.live implies and {
      st.track.reservations.client == holders.filter(x => not(isRelay(x))).size(),
      st.track.reservations.relay == holders.filter(x => isRelay(x)).size(),
    }

  // A creation fails only once no upstream SUBSCRIBE is in flight for it.
  val creationFailsLast: bool =
    st.tasks.forall(t =>
      t.phase == Subscribing implies st.creations.get(t.gen) != Failed)

  // Split horizon: a relay consumer is served only while the track has a
  // client producer or an attempt is not overdue, so two relays
  // feeding each other never keep a track alive between them.
  val splitHorizon: bool =
    val t = st.track
    t.consumers.exists(x => isRelay(x)) implies servesRelayConsumers(st)

  // With nothing in flight, a relay feeds the track by SUBSCRIBE only while
  // a client receives it.
  val quiescentRelayUpstreamsServeClients: bool =
    quiescent implies st.track.producers.forall(p =>
      (p.initiator == BySubscriber and isRelay(p.pub)) implies st.track.consumers.exists(x => not(isRelay(x))))

  // A client SUBSCRIBE is refused only after a client lookup that covered it.
  val refusedViewersWereLookedUp: bool =
    SUBSCRIBERS.forall(x =>
      val sub = st.subs.get(x)
      (sub.phase == Waiting and not(sub.client) and st.creations.get(sub.gen) == Failed)
        implies sub.covered)

  // A round's lookups send a publisher one SUBSCRIBE unless the track lost its
  // publisher.
  val askedOncePerRound: bool =
    not(st.track.clientRound.repeated or st.track.relayRound.repeated)

  val safety: bool = and {
    askedOncePerRound,
    refusedViewersWereLookedUp,
    subscribedIsConsumer,
    unfedTrackIsCreating,
    noStuckCreation,
    noStuckClientWait,
    producersAreServed,
    heldEndsArePassed,
    quiescentUpstreamsAreNeeded,
    reservationsMatch,
    creationFailsLast,
    splitHorizon,
    quiescentRelayUpstreamsServeClients,
  }
}

// Two client publishers, two client subscribers and one remote relay that
// both publishes the track to this relay and subscribes to it.
// mbt: modules::directory::track::model_based_tests::the_code_follows_every_trace_of_the_model --step traceStep --max-steps 80
module relay_track {
  import track(
    PUBLISHERS = Set("p1", "p2", "r1"),
    SUBSCRIBERS = Set("s1", "s2", "r1"),
    RELAYS = Set("r1"),
  ).*

  action resolveOne = all { nondet c = oneOf(st.creators) resolve(c) }
  action dispatchOne = all { nondet c = oneOf(st.creators) dispatch(c) }

  // A viewer arrives during the relay's own lookup, which finds nobody, and
  // gets a lookup of its own.
  run viewerArrivingDuringTheRelaysLookupTest =
    init
      .then(subscribe("s1"))
      .then(subscribe("r1"))
      .then(resolveOne)
      .then(dispatchOne) // the viewer's lookup finds nobody; the relay's starts
      .then(resolveOne)
      .then(announce("r1"))
      .then(subscribe("s2"))
      .then(dispatchOne)
      .then(resolveOne)
      .then(dispatchOne)
      .expect(and {
        st.tasks.exists(t => t.pub == "r1"),
        st.creations.get(0) == Creating,
        safety,
      })
}

// The remote relay and one client: more traces reach the orders of those two
// that are rare among more sessions, such as the relay still waiting for a
// track whose client gave up.
// mbt: modules::directory::track::model_based_tests::the_code_follows_every_trace_of_the_model --step traceStep --max-steps 80
module relay_track_one_client {
  import track(
    PUBLISHERS = Set("r1"),
    SUBSCRIBERS = Set("s1", "r1"),
    RELAYS = Set("r1"),
  ).*
}

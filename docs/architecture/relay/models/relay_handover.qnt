// A model of one track across several relays while its publisher moves
// between them: which relay subscribes to which, and what each viewer is told.
// `track.qnt` has the steps inside one relay; here a relay's handling of one
// event is one step, and the messages between relays take any time.
//
// models: services/relay/src/modules/directory.rs
// models: services/relay/src/modules/directory/track.rs
// models: services/relay/src/modules/directory/publisher_search.rs
// models: services/relay/src/modules/control_plane/lost_track_lookup_job.rs
// models: services/relay/src/modules/control_plane/sequences/subscribe.rs
// models: services/relay/src/modules/control_plane/sequences/publish.rs
// models: services/relay/src/modules/control_plane/sequences/publish_namespace.rs
// models: services/relay/src/modules/control_plane/sequences/downstream_publish.rs
// models: services/relay/src/modules/control_plane/sequences/go_away.rs
// models: services/relay/src/modules/control_plane/sequences/drain_release.rs
// models: services/relay/src/modules/control_plane/upstream_publisher_resolver.rs
//
// Left out: a relay that exits or loses its sessions, the end of the drain
// timeout, stale routes in the route registry, prefix matches, publishers that
// refuse a SUBSCRIBE, answer it late or end the track themselves, objects,
// RENDEZVOUS_TIMEOUT, and the retries of a SUBSCRIBE whose track ended before it
// was accepted: the model refuses it, where the relay may start a new creation.
module relay_handover {
  const RELAYS: Set[str]
  // The relay each publisher session connects to.
  const HOME: str -> str
  // "N": PUBLISH_NAMESPACE, then answers SUBSCRIBE. "P": PUBLISH. "NP": both, in that order.
  const MODE: str -> str
  // A session that leaves only once its successor's route is registered.
  const NEXT: str -> str
  // moqt's `follow_go_away`: a publisher moves to its successor only once its
  // relay drains, and leaves once the relay released it.
  const FOLLOWS_GOAWAY: bool
  // Relays with a client that subscribed to the namespace but not the track.
  const WATCHERS: Set[str]
  // Relays with a client that subscribes to the track, once.
  const VIEWERS: Set[str]
  const DRAINABLE: Set[str]
  // `Track::serves_relay_consumers`: a track fed only by relays serves no relay.
  const SPLIT_HORIZON: bool
  // `MAX_LOOKUPS`: how often a relay that lost a track's publisher asks the same one before it ends
  // the track; here, how often it asks everyone. 0: no `LostTrackLookupJob`.
  const LOOKUPS: int
  // A PUBLISH_OK for a track the relay no longer serves is answered with the
  // reason `publisher_session_closed`, which starts a lookup.
  const FIX_PUBLISH_OK_REASON: bool
  // Publishers that never answer a SUBSCRIBE.
  const SILENT: Set[str]
  // Publishers that may answer only after their SUBSCRIBE is overdue.
  const SLOW: Set[str]
  // A SUBSCRIBE without an answer becomes overdue: publishers are looked up
  // again while it is waited for. false: nobody else is asked before moqt gives
  // it up after 10 s.
  const PATIENCE: bool
  // The properties `safety` covers.
  const CHECKED: Set[str]

  type Phase =
    | Out
    | Announced  // route registered, may have its OK; `join_tracks_wanting_publishers` next
    | Joined
    | Left

  // How a publisher session feeds the relay it is connected to.
  type Feed = NoFeed | Requested | BySubscribe | ByPublish

  type Publisher = { phase: Phase, feed: Feed, published: bool }

  // A subscription of relay `down` at relay `up`.
  type Link =
    | NoLink
    | Asked     // SUBSCRIBE under way to `up`
    | Waits     // `up` holds it until its own track is created
    | Accepted  // consumer at `up`; SUBSCRIBE_OK under way
    | OkDone    // as Accepted, but ended: PUBLISH_DONE follows the OK
    | Refused   // SUBSCRIBE_ERROR under way
    | Offered   // forwarded PUBLISH under way to `down`
    | Taken     // producer at `down`; PUBLISH_OK under way
    | Active
    | Ending    // ended at `up`; PUBLISH_DONE under way
    | EndedEarly // without FIX_PUBLISH_OK_REASON: as Ending, with a reason that starts no lookup
    | Leaving   // released at `down`; UNSUBSCRIBE under way

  type Kind = Sub | Pub
  type Key = { up: str, down: str, kind: Kind }

  type Viewer = Idle | Waiting | Served | Gone | Lost

  type State = {
    pubs: str -> Publisher,
    links: Key -> Link,
    viewers: str -> Viewer,
    // Lookups that asked everyone since a producer last joined the relay's track.
    lookups: str -> int,
    // Relays asked for the relay's viewer since its track last had a producer.
    tried: str -> Set[str],
    // `is_publisher_lost` of the end of the relay's latest producer to go.
    publisherLost: str -> bool,
    draining: Set[str],
    // Publishers whose SUBSCRIBE is overdue, and those moqt gave up on.
    overdue: Set[str],
    // SUBSCRIBEs of a relay at another one that are overdue.
    overdueLinks: Set[Key],
    gaveUp: Set[str],
    // PUBLISH_NAMESPACE and GOAWAY under way, as (from, to).
    announces: Set[(str, str)],
    goAways: Set[(str, str)],
    // A viewer was told SUBSCRIBE_ERROR, or PUBLISH_DONE, while an active relay had a publisher.
    wronglyRefused: bool,
    wronglyEnded: bool,
  }

  var st: State

  pure val PUBLISHERS = HOME.keys()
  pure val KEYS: Set[Key] = tuples(RELAYS, RELAYS, Set(Sub, Pub))
    .filter(t => t._1 != t._2).map(t => { up: t._1, down: t._2, kind: t._3 })

  action init = st' = {
    pubs: PUBLISHERS.mapBy(_ => { phase: Out, feed: NoFeed, published: false }),
    links: KEYS.mapBy(_ => NoLink),
    viewers: VIEWERS.mapBy(_ => Idle),
    lookups: RELAYS.mapBy(_ => 0),
    tried: RELAYS.mapBy(_ => Set()),
    publisherLost: RELAYS.mapBy(_ => true),
    draining: Set(),
    overdue: Set(),
    overdueLinks: Set(),
    gaveUp: Set(),
    announces: Set(),
    goAways: Set(),
    wronglyRefused: false,
    wronglyEnded: false,
  }

  // --- What a relay sees -------------------------------------------------

  pure def connected(p: Publisher): bool = p.phase == Announced or p.phase == Joined

  pure def announces(s: State, p: str): bool = MODE.get(p) != "P" and connected(s.pubs.get(p))

  // The publisher's namespace or track route is in the route registry.
  pure def hasRoute(s: State, p: str): bool = announces(s, p) or s.pubs.get(p).feed == ByPublish

  pure def localFeeds(s: State, r: str): Set[str] =
    PUBLISHERS.filter(p => HOME.get(p) == r and Set(BySubscribe, ByPublish).contains(s.pubs.get(p).feed))

  pure def relayFeeds(s: State, r: str): Set[Key] =
    KEYS.filter(k => k.down == r and Set(Taken, Active, Ending, EndedEarly).contains(s.links.get(k)))

  pure def isFed(s: State, r: str): bool = localFeeds(s, r) != Set() or relayFeeds(s, r) != Set()

  // A SUBSCRIBE to a client publisher is pending and not overdue.
  pure def isAsked(s: State, r: str): bool =
    PUBLISHERS.exists(p => HOME.get(p) == r and s.pubs.get(p).feed == Requested and not(s.overdue.contains(p)))

  pure def isOverdue(s: State, r: str): bool = s.overdue.exists(p => HOME.get(p) == r)

  // `PublisherSearch::client_producer` is `Creating`.
  pure def mayBringClient(s: State, r: str): bool = isAsked(s, r) or isOverdue(s, r)

  // `PublisherSearch::attempts`.
  pure def isPending(s: State, r: str): bool = or {
    isAsked(s, r),
    KEYS.exists(k => k.down == r and Set(Asked, Waits, Accepted, OkDone, Refused).contains(s.links.get(k))
      and not(s.overdueLinks.contains(k))),
  }

  // `Track::serves_relay_consumers`: an attempt to another relay does not count.
  pure def servesRelays(s: State, r: str): bool =
    not(SPLIT_HORIZON) or localFeeds(s, r) != Set() or isAsked(s, r)

  pure def viewerRemains(s: State, r: str): bool =
    VIEWERS.contains(r) and Set(Waiting, Served).contains(s.viewers.get(r))

  pure def downstreamRemains(s: State, r: str): bool =
    viewerRemains(s, r) or KEYS.exists(k =>
      k.up == r and Set(Waits, Accepted, Active, Leaving).contains(s.links.get(k)))

  // `find_namespace_subscribers`: active relays with a namespace subscriber or a watched track.
  pure def interested(s: State, r: str): Set[str] =
    RELAYS.filter(d => d != r and not(s.draining.contains(d)) and (WATCHERS.contains(d) or viewerRemains(s, d)))

  // No message is under way and no relay has a request to answer.
  val quiescent: bool = and {
    st.announces == Set(),
    st.goAways == Set(),
    KEYS.forall(k => Set(NoLink, Active).contains(st.links.get(k))),
    PUBLISHERS.forall(p => st.pubs.get(p).feed != Requested and st.pubs.get(p).phase != Announced),
  }

  // --- Transitions of one relay ------------------------------------------

  pure def request(s: State, publishers: Set[str]): State =
    { ...s, pubs: PUBLISHERS.mapBy(p =>
        val pub = s.pubs.get(p)
        if (publishers.contains(p) and pub.feed == NoFeed) { ...pub, feed: Requested } else pub) }

  pure def localPublishers(s: State, r: str): Set[str] =
    PUBLISHERS.filter(p => HOME.get(p) == r and announces(s, p) and s.pubs.get(p).feed == NoFeed and not(s.gaveUp.contains(p)))

  pure def requestRelays(s: State, r: str, skip: Set[str]): State =
    val asked = KEYS.filter(k => and {
      k.kind == Sub, k.down == r, s.links.get(k) == NoLink,
      not(skip.contains(k.up)), not(s.draining.contains(k.up)),
      PUBLISHERS.exists(p => HOME.get(p) == k.up and hasRoute(s, p)),
    })
    {
      ...s,
      links: KEYS.mapBy(k => if (asked.contains(k)) Asked else s.links.get(k)),
      tried: if (viewerRemains(s, r)) s.tried.set(r, s.tried.get(r).union(asked.map(k => k.up))) else s.tried,
    }

  // `UpstreamPublisherResolver::resolve`, then `subscribe_publishers`.
  pure def lookUp(s: State, r: str, skip: Set[str]): State =
    requestRelays(request(s, localPublishers(s, r)), r, skip)

  pure def endConsumers(s: State, r: str): State =
    { ...s, links: KEYS.mapBy(k =>
        val link = s.links.get(k)
        if (k.up != r) link
        else match link {
          | Waits => Refused
          | Accepted => OkDone
          | Active => Ending
          | Leaving => NoLink
          | _ => link
        }) }

  // `end_relay_consumers`; `atUp` answers a SUBSCRIBE still waiting for the creation.
  pure def endRelayConsumers(s: State, r: str): State =
    if (servesRelays(s, r)) s
    else
      { ...s, links: KEYS.mapBy(k =>
          if (k.up == r and s.links.get(k) == Waits) Waits else endConsumers(s, r).links.get(k)) }

  // `release_unwanted_producers`.
  pure def release(s: State, r: str): State =
    val downstream = downstreamRemains(s, r)
    val drained = s.draining.contains(r) and not(downstream)
    {
      ...s,
      pubs: PUBLISHERS.mapBy(p =>
        val pub = s.pubs.get(p)
        if (HOME.get(p) == r and ((pub.feed == BySubscribe and not(downstream)) or (pub.feed == ByPublish and drained)))
          { ...pub, feed: NoFeed }
        else pub),
      links: KEYS.mapBy(k =>
        val link = s.links.get(k)
        val released = k.down == r and (if (k.kind == Sub) not(viewerRemains(s, r)) else drained)
        if (not(released)) link
        else if (link == Active or link == Taken) Leaving
        else if (link == Ending or link == EndedEarly) NoLink
        else link),
    }

  // `ReleaseUnwatchedPublishes`: not while a forwarded PUBLISH is unanswered.
  pure def releaseUnwatched(s: State, r: str): State =
    val offered = KEYS.exists(k => k.up == r and Set(Offered, Taken).contains(s.links.get(k)))
    if (s.draining.contains(r) and not(offered) and not(downstreamRemains(s, r))) release(s, r) else s

  // `PublisherSearch::producer_joined`, for a relay that may have taken a producer.
  pure def joined(s: State, r: str): State =
    if (isFed(s, r)) { ...s, lookups: s.lookups.set(r, 0), tried: s.tried.set(r, Set()) } else s

  pure def relayWaits(s: State, r: str): bool = KEYS.exists(k => k.up == r and s.links.get(k) == Waits)

  // What follows the end of a producer or a pending producer of relay `r`.
  pure def settle(s: State, r: str): State =
    if (not(isFed(s, r)) and not(isPending(s, r)))
      val served = VIEWERS.contains(r) and s.viewers.get(r) == Served
      // Only a track that lost its publisher asks those that refused again, and
      // only once no answer is awaited; any other lookup asks who is new.
      val asksEveryone = and {
        served,
        not(isOverdue(s, r)),
        not(s.overdueLinks.exists(k => k.down == r)),
        s.lookups.get(r) < LOOKUPS,
      }
      val again = lookUp(s, r, if (asksEveryone) Set() else s.tried.get(r))
      val wanted = if (served) s.publisherLost.get(r) else viewerRemains(s, r)
      // Without PATIENCE no lookup follows a timeout (`givenUp`).
      val mayLookUp = LOOKUPS > 0 and (PATIENCE or s.lookups.get(r) < LOOKUPS)
      if (wanted and mayLookUp and again != s)
        val looked = endRelayConsumers(again, r)
        if (asksEveryone) { ...looked, lookups: s.lookups.set(r, s.lookups.get(r) + 1) } else looked
      // For a relay that waits, publishers of this relay not asked yet.
      else if (PATIENCE and relayWaits(s, r) and localPublishers(s, r) != Set())
        request(s, localPublishers(s, r))
      // An overdue answer still counts; one of another relay only for a viewer.
      else if (isOverdue(s, r) and (viewerRemains(s, r) or relayWaits(s, r))) s
      else if (viewerRemains(s, r) and s.overdueLinks.exists(k => k.down == r))
        { ...s, links: KEYS.mapBy(k => if (k.up == r and s.links.get(k) == Waits) Refused else s.links.get(k)) }
      else
        val ended = endConsumers(s, r)
        if (not(viewerRemains(s, r))) ended
        else
          val available = PUBLISHERS.exists(p =>
            not(SILENT.contains(p)) and hasRoute(s, p) and not(s.draining.contains(HOME.get(p))))
          {
            ...ended,
            viewers: s.viewers.set(r, Lost),
            tried: s.tried.set(r, Set()),
            wronglyRefused: s.wronglyRefused or (available and not(served)),
            wronglyEnded: s.wronglyEnded or (available and served),
          }
    else endRelayConsumers(s, r)

  // A producer of relay `r` ended; `lost`: its publisher's session closed.
  pure def producerEnded(s: State, r: str, lost: bool): State =
    settle({ ...s, publisherLost: s.publisherLost.set(r, lost) }, r)

  pure def setLink(s: State, k: Key, link: Link): State =
    { ...s, links: s.links.set(k, link), overdueLinks: s.overdueLinks.exclude(Set(k)) }

  // A relay's SUBSCRIBE at `k.up`, on arrival or once the creation it waited for ended.
  pure def answer(s: State, k: Key): State =
    val local = localPublishers(s, k.up)
    if (localFeeds(s, k.up) != Set() or (not(SPLIT_HORIZON) and isFed(s, k.up))) setLink(s, k, Accepted)
    // Not for a SUBSCRIBE pending at a relay: two relays would wait for each other.
    else if (local != Set() or mayBringClient(s, k.up)) setLink(request(s, local), k, Waits)
    else release(setLink(s, k, Refused), k.up)

  // --- Publishers --------------------------------------------------------

  pure def setPub(s: State, p: str, pub: Publisher): State = { ...s, pubs: s.pubs.set(p, pub) }

  // `reconcile_publisher` and PUBLISH_NAMESPACE_OK.
  action announce(p: str): bool = all {
    MODE.get(p) != "P",
    st.pubs.get(p).phase == Out,
    not(st.draining.contains(HOME.get(p))),
    // Beside a silent publisher, one that answers is always there.
    SILENT != Set() implies NEXT.keys().forall(old => NEXT.get(old) == p implies connected(st.pubs.get(old))),
    FOLLOWS_GOAWAY implies NEXT.keys().forall(old =>
      NEXT.get(old) == p implies (connected(st.pubs.get(old)) and st.draining.contains(HOME.get(old)))),
    st' = setPub(st, p, { ...st.pubs.get(p), phase: Announced }),
  }

  // `join_tracks_wanting_publishers`, then `announce_to_subscriber_relays`.
  action join(p: str): bool = all {
    st.pubs.get(p).phase == Announced,
    val r = HOME.get(p)
    val open = setPub(st, p, { ...st.pubs.get(p), phase: Joined })
    val asked = if (downstreamRemains(open, r)) request(open, Set(p)) else open
    st' = { ...asked, announces: asked.announces.union(interested(st, r).map(d => (r, d))) },
  }

  // PUBLISH: `register_published_subscription`, then `notify_remote_subscribers`.
  action publish(p: str): bool = all {
    val pub = st.pubs.get(p)
    val r = HOME.get(p)
    all {
      not(pub.published),
      if (MODE.get(p) == "P") pub.phase == Out and not(st.draining.contains(r))
      else MODE.get(p) == "NP" and pub.phase == Joined,
      st' = releaseUnwatched(joined({
        ...setPub(st, p, { phase: Joined, feed: ByPublish, published: true }),
        links: KEYS.mapBy(k =>
          if (k.kind == Pub and k.up == r and st.links.get(k) == NoLink and interested(st, r).contains(k.down)) Offered
          else st.links.get(k)),
      }, r), r),
    },
  }

  // The publisher answers SUBSCRIBE_OK; `add_upstream_subscription_to_track`.
  action publisherAnswers(p: str): bool = all {
    not(SILENT.contains(p)),
    st.pubs.get(p).feed == Requested,
    val r = HOME.get(p)
    val feed = if (downstreamRemains(st, r)) BySubscribe else NoFeed
    st' = settle(joined({
      ...setPub(st, p, { ...st.pubs.get(p), feed: feed }),
      overdue: st.overdue.exclude(Set(p)),
    }, r), r),
  }

  // An announced publisher joins the tracks of its relay within milliseconds,
  // long before anything is overdue or times out.
  pure def noJoinUnderWay(s: State, r: str): bool =
    PUBLISHERS.forall(p => HOME.get(p) == r implies s.pubs.get(p).phase != Announced)

  action becomesOverdue(p: str): bool = all {
    PATIENCE and SILENT.union(SLOW).contains(p),
    st.pubs.get(p).feed == Requested and not(st.overdue.contains(p)),
    noJoinUnderWay(st, HOME.get(p)),
    st' = settle({ ...st, overdue: st.overdue.union(Set(p)) }, HOME.get(p)),
  }

  // moqt ends the SUBSCRIBE with a timeout. Without PATIENCE no lookup follows.
  pure def givenUp(s: State, r: str): State =
    settle(if (PATIENCE or isFed(s, r)) s else { ...s, lookups: s.lookups.set(r, LOOKUPS) }, r)

  action giveUp(p: str): bool = all {
    SILENT.contains(p),
    st.pubs.get(p).feed == Requested and (PATIENCE implies st.overdue.contains(p)),
    noJoinUnderWay(st, HOME.get(p)),
    st' = givenUp({
      ...setPub(st, p, { ...st.pubs.get(p), feed: NoFeed }),
      overdue: st.overdue.exclude(Set(p)), gaveUp: st.gaveUp.union(Set(p)),
    }, HOME.get(p)),
  }

  // Relay `r` cannot answer a relay's SUBSCRIBE before a slow or silent
  // publisher has.
  pure def awaitsLateAnswer(s: State, r: str): bool = and {
    localFeeds(s, r) == Set(),
    noJoinUnderWay(s, r),
    SILENT.union(SLOW).exists(p => HOME.get(p) == r and s.pubs.get(p).feed == Requested),
    // Another publisher answers long before.
    PUBLISHERS.forall(p => (HOME.get(p) == r and s.pubs.get(p).feed == Requested) implies SILENT.union(SLOW).contains(p)),
  }

  action linkBecomesOverdue(k: Key): bool = all {
    PATIENCE,
    st.links.get(k) == Waits and not(st.overdueLinks.contains(k)),
    awaitsLateAnswer(st, k.up),
    st' = settle({ ...st, overdueLinks: st.overdueLinks.union(Set(k)) }, k.down),
  }

  // The SUBSCRIBE of `k.down` is older than the one `k.up` waits for, so it
  // times out first.
  action linkGivenUp(k: Key): bool = all {
    st.links.get(k) == Waits and (PATIENCE implies st.overdueLinks.contains(k)),
    awaitsLateAnswer(st, k.up),
    // Its publisher's SUBSCRIBE at `k.up` is overdue by then.
    SILENT.exists(p => HOME.get(p) == k.up and st.pubs.get(p).feed == Requested and
      (PATIENCE implies st.overdue.contains(p))),
    st' = givenUp(setLink(st, k, NoLink), k.down),
  }

  action leave(p: str): bool = all {
    // A silent publisher stays, or the track's publishers change without a move.
    not(SILENT.contains(p)),
    connected(st.pubs.get(p)),
    NEXT.keys().contains(p) implies hasRoute(st, NEXT.get(p)),
    (FOLLOWS_GOAWAY and NEXT.keys().contains(p)) implies
      (st.draining.contains(HOME.get(p)) and st.pubs.get(p).feed == NoFeed),
    st' = producerEnded({ ...setPub(st, p, { phase: Left, feed: NoFeed, published: true }), overdue: st.overdue.exclude(Set(p)) }, HOME.get(p), true),
  }

  // --- Viewers -----------------------------------------------------------

  action view(r: str): bool = all {
    st.viewers.get(r) == Idle,
    not(st.draining.contains(r)),
    // A viewer that finds no publisher at all is refused rightly; start once there is one.
    PUBLISHERS.exists(p =>
      not(SILENT.contains(p)) and hasRoute(st, p) and not(st.draining.contains(HOME.get(p)))),
    val waiting = { ...st, viewers: st.viewers.set(r, Waiting) }
    st' =
      if (isFed(st, r)) { ...st, viewers: st.viewers.set(r, Served) }
      else if (isPending(st, r)) waiting
      else settle(lookUp(waiting, r, Set()), r),
  }

  // The creation the viewer waited for ended with a producer.
  action viewerServed(r: str): bool = all {
    st.viewers.get(r) == Waiting,
    isFed(st, r),
    st' = { ...st, viewers: st.viewers.set(r, Served) },
  }

  action unview(r: str): bool = all {
    st.viewers.get(r) == Served,
    st' = settle(release({ ...st, viewers: st.viewers.set(r, Gone) }, r), r),
  }

  // --- Messages between relays -------------------------------------------

  action atUp(k: Key): bool = {
    val link = st.links.get(k)
    any {
      all { link == Asked, st' = answer(st, k) },
      all { link == Waits, localFeeds(st, k.up) != Set() or not(mayBringClient(st, k.up)), st' = answer(st, k) },
      // PUBLISH_OK of the forwarded PUBLISH registers the consumer.
      all {
        link == Taken,
        st' = releaseUnwatched(setLink(st, k,
          if (isFed(st, k.up) and servesRelays(st, k.up)) Active
          else if (FIX_PUBLISH_OK_REASON) Ending
          else EndedEarly), k.up),
      },
      all { link == Leaving, st' = settle(release(setLink(st, k, NoLink), k.up), k.up) },
    }
  }

  action atDown(k: Key): bool = {
    val link = st.links.get(k)
    any {
      all { link == Offered, st' = releaseUnwatched(joined(setLink(st, k, Taken), k.down), k.down) },
      all { link == Accepted, st' = settle(joined(setLink(st, k, if (viewerRemains(st, k.down)) Active else Leaving), k.down), k.down) },
      all { link == Refused, st' = settle(setLink(st, k, NoLink), k.down) },
      all {
        Set(OkDone, Ending, EndedEarly).contains(link),
        st' = producerEnded(setLink(st, k, NoLink), k.down, link != EndedEarly),
      },
    }
  }

  // `join_tracks_wanting_publisher_relays`.
  action announced(from: str, dest: str): bool = all {
    st.announces.contains((from, dest)),
    val taken = { ...st, announces: st.announces.exclude(Set((from, dest))) }
    st' = if (viewerRemains(st, dest)) requestRelays(taken, dest, Set()) else taken,
  }

  // --- Drain -------------------------------------------------------------

  // `mark_draining`, GOAWAY to every session and `ReleaseUnwatchedPublishes`,
  // for the PUBLISHes of client sessions and those relays forwarded.
  action drain(r: str): bool = all {
    not(st.draining.contains(r)),
    val draining = { ...st, draining: st.draining.union(Set(r)), goAways: st.goAways.union(RELAYS.exclude(Set(r)).map(d => (r, d))) }
    val released = releaseUnwatched(draining, r)
    st' = { ...draining,
      pubs: released.pubs,
      links: KEYS.mapBy(k => if (k.kind == Pub) released.links.get(k) else draining.links.get(k)),
    },
  }

  // `GoAway::handle` of a relay's GOAWAY.
  action goAway(from: str, dest: str): bool = all {
    st.goAways.contains((from, dest)),
    val taken = { ...st, goAways: st.goAways.exclude(Set((from, dest))) }
    st' = if (relayFeeds(st, dest).exists(k => k.up == from)) lookUp(taken, dest, Set()) else taken,
  }

  action step = any {
    nondet p = oneOf(PUBLISHERS)
    any { announce(p), join(p), publish(p), publisherAnswers(p), leave(p), becomesOverdue(p), giveUp(p) },
    all { VIEWERS != Set(), nondet r = oneOf(VIEWERS) any { view(r), viewerServed(r), unview(r) } },
    nondet k = oneOf(KEYS)
    any { atUp(k), atDown(k), linkBecomesOverdue(k), linkGivenUp(k) },
    all { st.announces != Set(), nondet a = oneOf(st.announces) announced(a._1, a._2) },
    all { st.goAways != Set(), nondet g = oneOf(st.goAways) goAway(g._1, g._2) },
    all { DRAINABLE != Set(), nondet r = oneOf(DRAINABLE) drain(r) },
  }

  // --- Properties --------------------------------------------------------

  // Relays do not keep a track alive between them once no client publishes it.
  val noRelayLoop: bool =
    (quiescent and RELAYS.forall(r => localFeeds(st, r) == Set())) implies KEYS.forall(k => st.links.get(k) == NoLink)

  val viewerNotRefused: bool = not(st.wronglyRefused)
  val viewerNotEnded: bool = not(st.wronglyEnded)

  // A draining relay without a subscriber of the track receives it from no one.
  val drainedIsReleased: bool =
    quiescent implies st.draining.forall(r => downstreamRemains(st, r) or not(isFed(st, r)))

  // Only silent publishers are waited for.
  val waitsForSilence: bool = and {
    st.announces == Set(),
    st.goAways == Set(),
    KEYS.forall(k => or {
      Set(NoLink, Active).contains(st.links.get(k)),
      // A client publisher feeding `k.up` lets it answer at once.
      and {
        st.links.get(k) == Waits,
        PATIENCE implies st.overdueLinks.contains(k),
        awaitsLateAnswer(st, k.up),
      },
    }),
    PUBLISHERS.forall(p => st.pubs.get(p).phase != Announced and
      (st.pubs.get(p).feed == Requested implies (SILENT.contains(p) and (PATIENCE implies st.overdue.contains(p))))),
  }

  // No viewer waits for a silent publisher while another one could serve it.
  val silenceStarvesNoViewer: bool = waitsForSilence implies VIEWERS.forall(r =>
    (viewerRemains(st, r) and PUBLISHERS.exists(p =>
      not(SILENT.contains(p)) and hasRoute(st, p) and not(st.draining.contains(HOME.get(p))))) implies isFed(st, r))

  val safety: bool = and {
    CHECKED.contains("silenceStarvesNoViewer") implies silenceStarvesNoViewer,
    CHECKED.contains("noRelayLoop") implies noRelayLoop,
    CHECKED.contains("viewerNotRefused") implies viewerNotRefused,
    CHECKED.contains("viewerNotEnded") implies viewerNotEnded,
    CHECKED.contains("drainedIsReleased") implies drainedIsReleased,
  }
}

// Two relays forward PUBLISHes to each other. The subscriptions between them
// end with the last publisher.
// expect: ok
module watched_namespace {
  import relay_handover(
    RELAYS = Set("a", "b"), HOME = Map("old" -> "a", "new" -> "b"),
    MODE = Map("old" -> "P", "new" -> "P"), NEXT = Map("old" -> "new"),
    FOLLOWS_GOAWAY = false, WATCHERS = Set("a", "b"), VIEWERS = Set(), DRAINABLE = Set(),
    SPLIT_HORIZON = true, LOOKUPS = 3, FIX_PUBLISH_OK_REASON = true,
    SILENT = Set(), SLOW = Set(), PATIENCE = true,
    CHECKED = Set("noRelayLoop"),
  ).*
}

// Without the split horizon the two relays keep feeding each other.
// expect: violation
module watched_namespace_without_split_horizon {
  import relay_handover(
    RELAYS = Set("a", "b"), HOME = Map("old" -> "a", "new" -> "b"),
    MODE = Map("old" -> "P", "new" -> "P"), NEXT = Map("old" -> "new"),
    FOLLOWS_GOAWAY = false, WATCHERS = Set("a", "b"), VIEWERS = Set(), DRAINABLE = Set(),
    SPLIT_HORIZON = false, LOOKUPS = 3, FIX_PUBLISH_OK_REASON = true,
    SILENT = Set(), SLOW = Set(), PATIENCE = true,
    CHECKED = Set("noRelayLoop"),
  ).*
}

// A publisher that sends PUBLISH moves from a to b and closes its old session
// at once. No viewer is cut off.
// expect: ok
module move_publish {
  import relay_handover(
    RELAYS = Set("a", "b", "c"), HOME = Map("old" -> "a", "new" -> "b"),
    MODE = Map("old" -> "P", "new" -> "P"), NEXT = Map("old" -> "new"),
    FOLLOWS_GOAWAY = false, WATCHERS = Set("a", "b"), VIEWERS = Set("a", "c"), DRAINABLE = Set(),
    SPLIT_HORIZON = true, LOOKUPS = 3, FIX_PUBLISH_OK_REASON = true,
    SILENT = Set(), SLOW = Set(), PATIENCE = true,
    CHECKED = Set("noRelayLoop", "viewerNotRefused", "viewerNotEnded"),
  ).*
}

// Without `LostTrackLookupJob` a viewer is cut off.
// expect: violation
module move_publish_without_lookups {
  import relay_handover(
    RELAYS = Set("a", "b", "c"), HOME = Map("old" -> "a", "new" -> "b"),
    MODE = Map("old" -> "P", "new" -> "P"), NEXT = Map("old" -> "new"),
    FOLLOWS_GOAWAY = false, WATCHERS = Set("a", "b"), VIEWERS = Set("a", "c"), DRAINABLE = Set(),
    SPLIT_HORIZON = true, LOOKUPS = 0, FIX_PUBLISH_OK_REASON = true,
    SILENT = Set(), SLOW = Set(), PATIENCE = true,
    CHECKED = Set("viewerNotEnded"),
  ).*
}

// The same move by a publisher that only sends PUBLISH_NAMESPACE, to a relay
// without a viewer.
// expect: ok
module move_namespace {
  import relay_handover(
    RELAYS = Set("a", "b", "c"), HOME = Map("old" -> "a", "new" -> "b"),
    MODE = Map("old" -> "N", "new" -> "N"), NEXT = Map("old" -> "new"),
    FOLLOWS_GOAWAY = false, WATCHERS = Set(), VIEWERS = Set("c"), DRAINABLE = Set(),
    SPLIT_HORIZON = true, LOOKUPS = 3, FIX_PUBLISH_OK_REASON = true,
    SILENT = Set(), SLOW = Set(), PATIENCE = true,
    CHECKED = Set("noRelayLoop", "viewerNotRefused", "viewerNotEnded"),
  ).*
}

// The first SUBSCRIBE of a viewer reaches the relay the publisher just left.
// The viewer is not refused.
// expect: ok
module move_namespace_new_viewer {
  import relay_handover(
    RELAYS = Set("a", "b", "c"), HOME = Map("old" -> "a", "new" -> "b"),
    MODE = Map("old" -> "N", "new" -> "N"), NEXT = Map("old" -> "new"),
    FOLLOWS_GOAWAY = false, WATCHERS = Set(), VIEWERS = Set("c"), DRAINABLE = Set(),
    SPLIT_HORIZON = true, LOOKUPS = 3, FIX_PUBLISH_OK_REASON = true,
    SILENT = Set(), SLOW = Set(), PATIENCE = true,
    CHECKED = Set("viewerNotRefused"),
  ).*
}

// The publisher moves to b, whose viewer is fed by a, and the lookups of c reach
// b before b joins the publisher to its track.
// expect: ok
module move_namespace_watched_target {
  import relay_handover(
    RELAYS = Set("a", "b", "c"), HOME = Map("old" -> "a", "new" -> "b"),
    MODE = Map("old" -> "N", "new" -> "N"), NEXT = Map("old" -> "new"),
    FOLLOWS_GOAWAY = false, WATCHERS = Set(), VIEWERS = Set("b", "c"), DRAINABLE = Set(),
    SPLIT_HORIZON = true, LOOKUPS = 3, FIX_PUBLISH_OK_REASON = true,
    SILENT = Set(), SLOW = Set(), PATIENCE = true,
    CHECKED = Set("viewerNotEnded"),
  ).*
}

// Relay a drains and an SDK publisher follows its GOAWAY to b. No served viewer
// is cut off, even one whose SUBSCRIBE arrived during the move.
// expect: ok
module go_away {
  import relay_handover(
    RELAYS = Set("a", "b", "c"), HOME = Map("old" -> "a", "new" -> "b"),
    MODE = Map("old" -> "NP", "new" -> "NP"), NEXT = Map("old" -> "new"),
    FOLLOWS_GOAWAY = true, WATCHERS = Set("a"), VIEWERS = Set("c"), DRAINABLE = Set("a"),
    SPLIT_HORIZON = true, LOOKUPS = 3, FIX_PUBLISH_OK_REASON = true,
    SILENT = Set(), SLOW = Set(), PATIENCE = true,
    CHECKED = Set("noRelayLoop", "viewerNotRefused", "viewerNotEnded"),
  ).*
}

// A publisher that sent PUBLISH at a moves to b and only announces there. Its
// PUBLISH may reach c after a lost the track.
// expect: ok
module move_publish_to_namespace {
  import relay_handover(
    RELAYS = Set("a", "b", "c"), HOME = Map("old" -> "a", "new" -> "b"),
    MODE = Map("old" -> "P", "new" -> "N"), NEXT = Map("old" -> "new"),
    FOLLOWS_GOAWAY = false, WATCHERS = Set("c"), VIEWERS = Set("c"), DRAINABLE = Set(),
    SPLIT_HORIZON = true, LOOKUPS = 3, FIX_PUBLISH_OK_REASON = true,
    SILENT = Set(), SLOW = Set(), PATIENCE = true,
    CHECKED = Set("noRelayLoop", "viewerNotRefused", "viewerNotEnded"),
  ).*
}

// If a ends that forwarded PUBLISH with another reason, c ends its viewer
// without a lookup.
// expect: violation
module move_publish_to_namespace_without_fix_publish_ok_reason {
  import relay_handover(
    RELAYS = Set("a", "b", "c"), HOME = Map("old" -> "a", "new" -> "b"),
    MODE = Map("old" -> "P", "new" -> "N"), NEXT = Map("old" -> "new"),
    FOLLOWS_GOAWAY = false, WATCHERS = Set("c"), VIEWERS = Set("c"), DRAINABLE = Set(),
    SPLIT_HORIZON = true, LOOKUPS = 3, FIX_PUBLISH_OK_REASON = false,
    SILENT = Set(), SLOW = Set(), PATIENCE = true,
    CHECKED = Set("viewerNotEnded"),
  ).*
}

// A PUBLISH that reaches the draining relay after its GOAWAY is released too.
// expect: ok
module go_away_drain {
  import relay_handover(
    RELAYS = Set("a", "b", "c"), HOME = Map("old" -> "a", "new" -> "b"),
    MODE = Map("old" -> "NP", "new" -> "NP"), NEXT = Map("old" -> "new"),
    FOLLOWS_GOAWAY = true, WATCHERS = Set("a"), VIEWERS = Set("c"), DRAINABLE = Set("a"),
    SPLIT_HORIZON = true, LOOKUPS = 3, FIX_PUBLISH_OK_REASON = true,
    SILENT = Set(), SLOW = Set(), PATIENCE = true,
    CHECKED = Set("drainedIsReleased"),
  ).*
}

// A PUBLISH that b forwarded to a before a drained is released as well.
// expect: ok
module drain_forwarded_publish {
  import relay_handover(
    RELAYS = Set("a", "b", "c"), HOME = Map("old" -> "b", "new" -> "c"),
    MODE = Map("old" -> "P", "new" -> "P"), NEXT = Map("old" -> "new"),
    FOLLOWS_GOAWAY = false, WATCHERS = Set("a"), VIEWERS = Set(), DRAINABLE = Set("a"),
    SPLIT_HORIZON = true, LOOKUPS = 3, FIX_PUBLISH_OK_REASON = true,
    SILENT = Set(), SLOW = Set(), PATIENCE = true,
    CHECKED = Set("drainedIsReleased"),
  ).*
}

// Relay a has the track only from a PUBLISH that b forwarded, and asks its own
// publisher when the SUBSCRIBE of c arrives.
// expect: ok
module forwarded_publish {
  import relay_handover(
    RELAYS = Set("a", "b", "c"), HOME = Map("old" -> "b", "new" -> "a"),
    MODE = Map("old" -> "P", "new" -> "N"), NEXT = Map("old" -> "new"),
    FOLLOWS_GOAWAY = false, WATCHERS = Set("a"), VIEWERS = Set("c"), DRAINABLE = Set(),
    SPLIT_HORIZON = true, LOOKUPS = 3, FIX_PUBLISH_OK_REASON = true,
    SILENT = Set(), SLOW = Set(), PATIENCE = true,
    CHECKED = Set("viewerNotRefused"),
  ).*
}

// A publisher moves from a to b, where another one never answers. Both a viewer
// of b and one of c are served.
// expect: ok
module silent_publisher {
  import relay_handover(
    RELAYS = Set("a", "b", "c"), HOME = Map("old" -> "a", "new" -> "b", "mute" -> "b"),
    MODE = Map("old" -> "N", "new" -> "N", "mute" -> "N"), NEXT = Map("old" -> "new"),
    FOLLOWS_GOAWAY = false, WATCHERS = Set(), VIEWERS = Set("b", "c"), DRAINABLE = Set(),
    SPLIT_HORIZON = true, LOOKUPS = 3, FIX_PUBLISH_OK_REASON = true,
    SILENT = Set("mute"), SLOW = Set(), PATIENCE = true,
    CHECKED = Set("noRelayLoop", "viewerNotEnded", "silenceStarvesNoViewer"),
  ).*
}

// The silent publisher is connected to the relay of the viewer.
// expect: ok
module silent_publisher_beside_viewer {
  import relay_handover(
    RELAYS = Set("a", "b", "c"), HOME = Map("old" -> "a", "new" -> "b", "mute" -> "c"),
    MODE = Map("old" -> "N", "new" -> "N", "mute" -> "N"), NEXT = Map("old" -> "new"),
    FOLLOWS_GOAWAY = false, WATCHERS = Set(), VIEWERS = Set("c"), DRAINABLE = Set(),
    SPLIT_HORIZON = true, LOOKUPS = 3, FIX_PUBLISH_OK_REASON = true,
    SILENT = Set("mute"), SLOW = Set(), PATIENCE = true,
    CHECKED = Set("noRelayLoop", "viewerNotRefused", "viewerNotEnded", "silenceStarvesNoViewer"),
  ).*
}

// If c waits for the silent publisher until moqt gives it up, it ends its viewer,
// though b has the publisher that moved.
// expect: violation
module silent_publisher_beside_viewer_without_patience {
  import relay_handover(
    RELAYS = Set("a", "b", "c"), HOME = Map("old" -> "a", "new" -> "b", "mute" -> "c"),
    MODE = Map("old" -> "N", "new" -> "N", "mute" -> "N"), NEXT = Map("old" -> "new"),
    FOLLOWS_GOAWAY = false, WATCHERS = Set(), VIEWERS = Set("c"), DRAINABLE = Set(),
    SPLIT_HORIZON = true, LOOKUPS = 3, FIX_PUBLISH_OK_REASON = true,
    SILENT = Set("mute"), SLOW = Set(), PATIENCE = false,
    CHECKED = Set("viewerNotEnded"),
  ).*
}

// Known gap: b refuses c for its silent publisher just before another publisher
// announces itself at b. c does not ask a relay again that refused it, or every
// SUBSCRIBE of a track nobody has would be sent several times.
// expect: violation
module silent_publisher_refused_before_move {
  import relay_handover(
    RELAYS = Set("a", "b", "c"), HOME = Map("old" -> "a", "new" -> "b", "mute" -> "b"),
    MODE = Map("old" -> "N", "new" -> "N", "mute" -> "N"), NEXT = Map("old" -> "new"),
    FOLLOWS_GOAWAY = false, WATCHERS = Set(), VIEWERS = Set("c"), DRAINABLE = Set(),
    SPLIT_HORIZON = true, LOOKUPS = 3, FIX_PUBLISH_OK_REASON = true,
    SILENT = Set("mute"), SLOW = Set(), PATIENCE = true,
    CHECKED = Set("viewerNotRefused"),
  ).*
}

// A publisher that answers late is watched from another relay all the same.
// expect: ok
module slow_publisher {
  import relay_handover(
    RELAYS = Set("a", "b", "c"), HOME = Map("old" -> "b", "new" -> "a"),
    MODE = Map("old" -> "N", "new" -> "N"), NEXT = Map("old" -> "new"),
    FOLLOWS_GOAWAY = false, WATCHERS = Set(), VIEWERS = Set("b", "c"), DRAINABLE = Set(),
    SPLIT_HORIZON = true, LOOKUPS = 3, FIX_PUBLISH_OK_REASON = true,
    SILENT = Set(), SLOW = Set("old"), PATIENCE = true,
    CHECKED = Set("noRelayLoop", "viewerNotRefused", "viewerNotEnded"),
  ).*
}

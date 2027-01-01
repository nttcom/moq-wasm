// A model of what each SUBSCRIBE_NAMESPACE subscriber of one relay is told:
// the namespaces the relay holds ("the directory" below:
// services/relay/src/modules/namespace_registry/namespace_state.rs),
// the sequences that announce and withdraw them
// (control_plane/sequences/subscribe_namespace.rs, publish_namespace.rs,
// publish_namespace_done.rs, unsubscribe_namespace.rs and
// session_workers/session_cleanup.rs), the namespaces
// `NamespaceState::decide` records as announced on each session and what
// moqt's draft-18 session makes of
// each NAMESPACE and NAMESPACE_DONE (crates/moqt/src/modules/moqt/version/
// draft18/namespace_subscriptions.rs: `advertise_namespace`,
// `accept_namespace_subscription`, `move_namespace_subscription`; draft18.rs:
// the `PublishNamespaceDone` notification).
//
// Client publishers send PUBLISH_NAMESPACE, PUBLISH_NAMESPACE_DONE (naming
// its request on draft-18, all of the session's publications of the
// namespace on draft-14) and disconnect; a publication is keyed by (session,
// Request ID), here by (publisher, slot). Client subscribers hold at most one
// SUBSCRIBE_NAMESPACE of namespaces, update its prefix,
// UNSUBSCRIBE_NAMESPACE, refuse a forwarded PUBLISH_NAMESPACE or cancel one
// accepted. A draft-14 subscriber is sent PUBLISH_NAMESPACE even without a
// subscription (`sendWithoutSubscription`). Each session handles its requests one at a time,
// and the sessions run concurrently. Each action is one step between two
// awaits: a directory operation, which also queues the announcements and
// withdrawals it causes, or the decision, record and send of the one at the
// head of a subscriber's queue (`NamespaceRegistry::enqueue`), which one task
// per session makes in order. Only the SUBSCRIBE_NAMESPACE that offers the
// published namespaces queues them all and then waits for them.
// A loop visits namespaces in `TrackNamespace` order (`ORDER`).
// The namespace routes (namespace.qnt models them in full) appear as the
// routes the relay holds (`NamespaceState::held_routes`), which a reconcile
// registers or withdraws to match the directory. Only the registration a
// PUBLISH_NAMESPACE, SUBSCRIBE_NAMESPACE or update makes for itself may
// fail; the reconciles after a withdrawal never do. Publishers and
// subscribers are separate sessions: the relay tells a session of its own
// namespace like any other (`notify_local_subscribers`), so no subscriber is
// left out. Relay sessions, other relays, SUBSCRIBE_TRACKS and PUBLISH, a
// subscriber's disconnect and an update moqt answers TIMEOUT are left out.
//
// Simulate: npx @informalsystems/quint run --main relay_namespace_announcements --invariant safety namespace_announcements.qnt
//
// Model-based test: mbt.sh replays traces of the instance marked `// mbt:`
// (`traceStep`) on the relay (namespace_registry/model_based_tests.rs).
// Subscribers are draft-18 moqt sessions over in-memory links whose client
// half the test drives and listens to; publishers are scripted sessions.
// The test stops the relay's sequences at each reconcile, its delivery tasks
// before each announcement or withdrawal (`NamespaceStep::Deliver`) and each
// withdrawal before it reads its subscribers (`NamespaceStep::Withdraw`). moqt's
// client cannot update a prefix, and draft-18 has no way to refuse or cancel a
// NAMESPACE, so `traceStep` leaves updates, refusals, cancellations and the
// draft-14 PUBLISH_NAMESPACE sent without a subscription out.
module namespace_announcements {
  const PUBLISHERS: Set[str]
  const SUBSCRIBERS: Set[str]
  const NAMESPACES: Set[str]
  const PREFIXES: Set[str]
  // (prefix, namespace): the namespace lies under the prefix
  // (`TrackNamespace::starts_with`).
  const UNDER: Set[(str, str)]
  // Every subscriber and namespace, in the order the code visits them.
  const ORDER: List[str]
  // The Request IDs a publisher may hold publications of one namespace with.
  pure val SLOTS = Set(0, 1)

  pure def under(n: str, f: str): bool = UNDER.contains((f, n))

  pure def first(names: Set[str]): str = ORDER.select(name => names.contains(name)).head()

  type Publication = { pub: str, ns: str, slot: int }
  type Subscription = { sub: str, prefix: str }

  // moqt's view of the subscriber's SUBSCRIBE_NAMESPACE: unanswered with the
  // NAMESPACEs held for its REQUEST_OK, or answered with those advertised.
  type MoqtState = MNone | MHeld | MActive
  type MoqtSub = { state: MoqtState, prefix: str, held: Set[str], told: Set[str] }

  type Kind = Announcement | Withdrawal

  type PubPhase =
    | PIdle
    | PRouting        // PUBLISH_NAMESPACE in the directory; reconcile next
    | PUnregistered   // PUBLISH_NAMESPACE_DONE left the directory
    | PLeaving        // `cleanup_session`: namespaces left to withdraw

  // `reconciles` is whether a PUBLISH_NAMESPACE_DONE left no publication of
  // the namespace (`PeerRemoval::NoClientsRemain`). While `PLeaving`, `ns` is
  // the namespace withdrawn last.
  type PubTask = { phase: PubPhase, ns: str, slot: int, leaving: Set[str], reconciles: bool }

  // What decides, when its turn comes, whether a queued entry is sent.
  type Check =
    | CPublished   // an announcement: somebody publishes the namespace
    | CWithdrawn   // a withdrawal: nobody but `pub` publishes it
    | CStillBy     // the announcement after a late DONE: `pub` publishes it

  // `pub` is "" once its session ended and its cleanup queued every
  // withdrawal: it publishes nothing, and a session connecting under the same
  // name is another one. A `CStillBy` announcement goes right after a
  // `CWithdrawn` one that is sent. `offered`: the SUBSCRIBE_NAMESPACE waits
  // for this entry.
  type Entry = { ns: str, check: Check, pub: str, offered: bool }

  type SubPhase =
    | SIdle
    | SRouting      // SUBSCRIBE_NAMESPACE in the directory; reconcile next
    | SFailing      // reconcile failed and left the directory; error next
    | SOffering     // `forward_matching_publications`
    | URouting      // update: new prefix in the directory; reconcile next
    | UFailing      // update's reconcile failed; error next
    | UReleasing    // update answered; old prefix leaves the directory next
    | UForgetting   // `NamespaceState::forget_announced` next
    | UnReleasing   // UNSUBSCRIBE_NAMESPACE: leaves the directory next

  type SubTask = { phase: SubPhase, prefix: str, target: str }

  type State = {
    pubs: Set[Publication],
    subs: Set[Subscription],
    // `NamespaceState::announced`.
    rec: str -> Set[str],
    // The publications each announcement was decided for (`Announced::Sent`).
    recPubs: str -> Set[Publication],
    // The announcements decided under a subscription of the session that
    // still holds (`Announced::Sent::subscription`).
    recCovered: str -> Set[str],
    // The publications of a refused or cancelled announcement
    // (`Announced::Declined`): they are not announced to the subscriber again.
    refusedPubs: str -> Set[Publication],
    // The routes of namespaces and prefixes the relay holds.
    pubRoutes: Set[str],
    subRoutes: Set[str],
    moqt: str -> MoqtSub,
    // NAMESPACEs no subscription of the session covered, which moqt sends as
    // a PUBLISH_NAMESPACE request of its own.
    stray: str -> Set[str],
    // `NamespaceRegistry`'s announcements waiting for each session.
    queue: str -> List[Entry],
    pubTasks: str -> PubTask,
    subTasks: str -> SubTask,
    duplicate: bool,
    untoldDone: bool,
    strayAnnounced: bool,
    // The namespace a refusal or cancellation left to announce, before the
    // next entry of the queue.
    again: str -> Set[str],
    // History the properties read and no guard does: the publications of each
    // announcement the subscriber refused or cancelled, unless it was sent
    // without a subscription. A withdrawal that forgets the record resets
    // `refusedAnnounced`, which `reoffered` reads, and not `refusedSeen`: the
    // refused publications the session still holds with another Request ID
    // need not be told.
    refusedAnnounced: str -> Set[Publication],
    refusedSeen: str -> Set[Publication],
    reoffered: bool,
  }

  var s: State

  pure val idlePub: PubTask = { phase: PIdle, ns: "", slot: -1, leaving: Set(), reconciles: false }
  pure val idleSub: SubTask = { phase: SIdle, prefix: "", target: "" }
  pure val noMoqtSub: MoqtSub = { state: MNone, prefix: "", held: Set(), told: Set() }

  action init = s' = {
    pubs: Set(),
    subs: Set(),
    rec: SUBSCRIBERS.mapBy(_ => Set()),
    recCovered: SUBSCRIBERS.mapBy(_ => Set()),
    recPubs: SUBSCRIBERS.mapBy(_ => Set()),
    refusedPubs: SUBSCRIBERS.mapBy(_ => Set()),
    pubRoutes: Set(),
    subRoutes: Set(),
    moqt: SUBSCRIBERS.mapBy(_ => noMoqtSub),
    stray: SUBSCRIBERS.mapBy(_ => Set()),
    queue: SUBSCRIBERS.mapBy(_ => []),
    pubTasks: PUBLISHERS.mapBy(_ => idlePub),
    subTasks: SUBSCRIBERS.mapBy(_ => idleSub),
    duplicate: false,
    untoldDone: false,
    strayAnnounced: false,
    again: SUBSCRIBERS.mapBy(_ => Set()),
    refusedAnnounced: SUBSCRIBERS.mapBy(_ => Set()),
    refusedSeen: SUBSCRIBERS.mapBy(_ => Set()),
    reoffered: false,
  }

  // --- Directory --------------------------------------------------------

  pure def published(st: State, n: str): bool = st.pubs.exists(q => q.ns == n)

  // `NamespaceState::subscribers`.
  pure def subscribersOf(st: State, n: str): Set[str] =
    st.subs.filter(sb => under(n, sb.prefix)).map(sb => sb.sub)

  pure def publishedUnder(st: State, f: str): Set[str] =
    NAMESPACES.filter(n => under(n, f) and published(st, n))

  pure def publicationsOf(st: State, n: str): Set[Publication] = st.pubs.filter(q => q.ns == n)

  // Every publication of `n` is one the subscriber refused.
  pure def refusedBy(st: State, x: str, n: str): bool = and {
    st.refusedPubs.get(x).exists(q => q.ns == n),
    publicationsOf(st, n).subseteq(st.refusedPubs.get(x)),
  }

  // `bySub` with the subscriber's publications of `n` replaced by `pubs`.
  pure def setOf(bySub: str -> Set[Publication], x: str, n: str, pubs: Set[Publication]): str -> Set[Publication] =
    bySub.set(x, bySub.get(x).filter(q => q.ns != n).union(pubs))

  pure def addTo(bySub: str -> Set[Publication], x: str, pubs: Set[Publication]): str -> Set[Publication] =
    bySub.set(x, bySub.get(x).union(pubs))

  pure def keptOf(bySub: str -> Set[Publication], x: str, keep: (str) => bool): str -> Set[Publication] =
    bySub.set(x, bySub.get(x).filter(q => keep(q.ns)))

  // Forgets what was recorded of the subscriber's namespaces `keep` does not
  // hold of.
  pure def keepRecords(st: State, x: str, keep: (str) => bool): State =
    { ...st,
      rec: st.rec.set(x, st.rec.get(x).filter(n => keep(n))),
      recPubs: keptOf(st.recPubs, x, keep),
      refusedPubs: keptOf(st.refusedPubs, x, keep),
      refusedAnnounced: keptOf(st.refusedAnnounced, x, keep),
      refusedSeen: keptOf(st.refusedSeen, x, keep),
    }

  // --- Routes -----------------------------------------------------------

  // A reconcile that registers or withdraws the route to match the
  // directory.
  pure def reconcilePub(st: State, n: str): State =
    if (published(st, n)) { ...st, pubRoutes: st.pubRoutes.union(Set(n)) }
    else { ...st, pubRoutes: st.pubRoutes.exclude(Set(n)) }

  pure def reconcileSub(st: State, f: str): State =
    if (st.subs.exists(sb => sb.prefix == f)) { ...st, subRoutes: st.subRoutes.union(Set(f)) }
    else { ...st, subRoutes: st.subRoutes.exclude(Set(f)) }

  // The subscription leaves the directory; the last one of the prefix
  // withdraws its route (`cleanup_empty_namespace_subscription`).
  pure def releaseSub(st: State, x: str, f: str): State =
    val left = { ...st, subs: st.subs.exclude(Set({ sub: x, prefix: f })) }
    if (left.subs.exists(sb => sb.prefix == f)) left
    else { ...left, subRoutes: left.subRoutes.exclude(Set(f)) }

  // --- One announcement or withdrawal ----------------------------------

  pure def recordSent(st: State, x: str, n: str): State =
    { ...st,
      rec: st.rec.set(x, st.rec.get(x).union(Set(n))),
      recPubs: setOf(st.recPubs, x, n, publicationsOf(st, n)),
      refusedPubs: setOf(st.refusedPubs, x, n, Set()),
      recCovered: st.recCovered.set(x,
        if (subscribersOf(st, n).contains(x)) st.recCovered.get(x).union(Set(n))
        else st.recCovered.get(x).exclude(Set(n))),
    }

  // `NamespaceState::forget_one`.
  pure def forget(st: State, x: str, n: str): State =
    { ...st,
      rec: st.rec.set(x, st.rec.get(x).exclude(Set(n))),
      recPubs: setOf(st.recPubs, x, n, Set()),
      refusedPubs: setOf(st.refusedPubs, x, n, Set()),
    }

  pure def reofferedBy(st: State, x: str, n: str): bool =
    st.reoffered or (published(st, n) and publicationsOf(st, n).subseteq(st.refusedAnnounced.get(x)))

  // The record of `publish_namespace` / `publish_namespace_done`: the send
  // follows when `sent`. moqt's `begin_publish_subscribed_namespace` sends
  // nothing when no subscription of the session covers the namespace, and
  // the relay then takes the record back.
  pure def record(st: State, x: str, n: str, kind: Kind): { st: State, sent: bool } =
    val announced = st.rec.get(x).contains(n)
    val m = st.moqt.get(x)
    val covered = m.state != MNone and under(n, m.prefix)
    match kind {
      | Announcement =>
        if (announced or not(covered) or refusedBy(st, x, n)) { st: st, sent: false }
        else { st: recordSent(st, x, n), sent: true }
      | Withdrawal =>
        // A refusal stands while the session still publishes the namespace
        // with another Request ID.
        if (not(announced) and published(st, n) and st.refusedPubs.get(x).exists(q => q.ns == n))
          { st: st, sent: false }
        else
          { st: { ...forget(st, x, n), refusedAnnounced: setOf(st.refusedAnnounced, x, n, Set()) }, sent: announced }
    }

  // What the subscriber's application was told, net: by NAMESPACE on its
  // subscription or by a PUBLISH_NAMESPACE request, both of which moqt raises
  // as `SessionEvent::PublishNamespace`.
  pure def toldTo(st: State, x: str): Set[str] = st.moqt.get(x).told.union(st.stray.get(x))

  // The send, as moqt's draft-18 session handles it: a NAMESPACE is
  // held until REQUEST_OK, swallowed when advertised, and sent as a
  // PUBLISH_NAMESPACE request when no subscription covers it; a DONE ends
  // whichever of them told of it, or is dropped.
  pure def deliver(st: State, x: str, n: str, kind: Kind): State =
    val m = st.moqt.get(x)
    val covered = m.state != MNone and under(n, m.prefix)
    match kind {
      | Announcement =>
        val flagged = {
          ...st,
          duplicate: st.duplicate or toldTo(st, x).union(m.held).contains(n),
          reoffered: reofferedBy(st, x, n),
        }
        if (not(covered))
          { ...flagged, stray: st.stray.set(x, st.stray.get(x).union(Set(n))), strayAnnounced: true }
        else if (m.state == MHeld)
          { ...flagged, moqt: st.moqt.set(x, { ...m, held: m.held.union(Set(n)) }) }
        else
          { ...flagged, moqt: st.moqt.set(x, { ...m, told: m.told.union(Set(n)) }) }
      | Withdrawal =>
        if (m.state == MHeld and m.held.contains(n))
          { ...st, moqt: st.moqt.set(x, { ...m, held: m.held.exclude(Set(n)) }) }
        else if (m.state == MActive and m.told.contains(n))
          { ...st, moqt: st.moqt.set(x, { ...m, told: m.told.exclude(Set(n)) }) }
        else if (st.stray.get(x).contains(n))
          { ...st, stray: st.stray.set(x, st.stray.get(x).exclude(Set(n))) }
        else { ...st, untoldDone: st.untoldDone or covered }
    }

  // draft-14 §6.2: the subscriber refuses a forwarded PUBLISH_NAMESPACE or
  // cancels one it accepted; the relay, once it gets there in the session's
  // queue, sends no DONE and does not announce the publications that
  // announcement was decided for again (`NamespaceState::decline`). Unless the
  // subscription the announcement was decided under still covers the namespace,
  // it forgets the record instead. Either way it then offers a covering
  // subscription the namespace again, for what was skipped while the record
  // stood.
  pure def decline(st: State, x: str, n: str): State = {
    val m = st.moqt.get(x)
    val recorded = st.rec.get(x).contains(n)
    val subscribed = subscribersOf(st, n).contains(x)
    val holds = st.recCovered.get(x).contains(n) and subscribed
    val unsubscribed = st.stray.get(x).contains(n)
    val told = { ...st,
      moqt: st.moqt.set(x, { ...m, told: m.told.exclude(Set(n)), held: m.held.exclude(Set(n)) }),
      stray: st.stray.set(x, st.stray.get(x).exclude(Set(n))),
      again:
        if (recorded and subscribed) st.again.set(x, st.again.get(x).union(Set(n)))
        else st.again,
      refusedAnnounced:
        if (recorded and not(unsubscribed) and subscribed)
          addTo(st.refusedAnnounced, x, st.recPubs.get(x).filter(q => q.ns == n))
        else st.refusedAnnounced,
      refusedSeen:
        if (recorded and not(unsubscribed) and subscribed)
          addTo(st.refusedSeen, x, st.recPubs.get(x).filter(q => q.ns == n))
        else st.refusedSeen,
    }
    if (not(recorded)) told
    else if (holds)
      { ...forget(told, x, n), refusedPubs: setOf(told.refusedPubs, x, n, st.recPubs.get(x).filter(q => q.ns == n)) }
    else forget(told, x, n)
  }

  // --- Queues -----------------------------------------------------------

  pure def entry(n: str, check: Check, p: str): Entry =
    { ns: n, check: check, pub: p, offered: false }

  // `e` adds nothing while an entry waits that is not `offered` and would send
  // the same: the same namespace and check, and for a withdrawal the same
  // publisher (`LatestJob`). The head is being delivered and no longer waits.
  pure def waits(q: List[Entry], e: Entry): bool =
    q.indices().exists(i =>
      val w = q[i]
      and {
        i > 0,
        not(w.offered),
        w.ns == e.ns,
        w.check == e.check,
        e.check != CWithdrawn or w.pub == e.pub,
      })

  // `e` queued for every subscriber of its namespace.
  pure def enqueue(st: State, e: Entry): State =
    val wanting = subscribersOf(st, e.ns)
    { ...st, queue: st.queue.keys().mapBy(x =>
        if (wanting.contains(x) and not(waits(st.queue.get(x), e))) st.queue.get(x).append(e)
        else st.queue.get(x)) }

  // The entries of a publisher whose session ended.
  pure def forgetPublisher(st: State, p: str): State =
    { ...st, queue: st.queue.keys().mapBy(x =>
        st.queue.get(x).foldl([], (q, e) => q.append(if (e.pub == p) { ...e, pub: "" } else e))) }

  pure def setSub(st: State, x: str, t: SubTask): State = { ...st, subTasks: st.subTasks.set(x, t) }

  // `forward_matching_publications` queues every namespace it offers, then
  // waits for them, or ends when there is none.
  pure def offer(st: State, x: str, namespaces: Set[str]): State =
    if (namespaces == Set()) setSub(st, x, idleSub)
    else
      val queued = ORDER.select(n => namespaces.contains(n)).foldl(st.queue.get(x), (q, n) =>
        q.append({ ...entry(n, CPublished, ""), offered: true }))
      { ...st, queue: st.queue.set(x, queued) }

  // An announcement goes out while the namespace is published, a late DONE's
  // one while the session still publishes it, and a withdrawal while no other
  // session publishes it.
  pure def isDue(st: State, e: Entry): bool = match e.check {
    | CPublished => published(st, e.ns)
    | CWithdrawn => not(st.pubs.exists(q => q.ns == e.ns and q.pub != e.pub))
    | CStillBy => st.pubs.exists(q => q.pub == e.pub and q.ns == e.ns)
  }

  // The delivery task of one session: the decision, `record` and the send of
  // the entry at the head of its queue.
  action send(x: str): bool = all {
    s.again.get(x) == Set(),
    s.queue.get(x).length() > 0,
    val e = s.queue.get(x).head()
    val rest = s.queue.get(x).tail()
    val kind = if (e.check == CWithdrawn) Withdrawal else Announcement
    val r = if (isDue(s, e)) record(s, x, e.ns, kind) else { st: s, sent: false }
    val sent = if (r.sent) deliver(r.st, x, e.ns, kind) else r.st
    val after =
      if (r.sent and e.check == CWithdrawn)
        List(entry(e.ns, CStillBy, e.pub)).concat(rest)
      else rest
    val popped = { ...sent, queue: sent.queue.set(x, after) }
    // The SUBSCRIBE_NAMESPACE ends with the last entry it waits for.
    val offerEnded = e.offered and popped.queue.get(x).select(w => w.offered).length() == 0
    s' = if (offerEnded) setSub(popped, x, idleSub) else popped,
  }

  // A draft-14 session (no prefix updates) is sent PUBLISH_NAMESPACE also when
  // it unsubscribed while the announcement waited: moqt needs no subscription
  // for it.
  action sendWithoutSubscription(x: str): bool = all {
    s.again.get(x) == Set(),
    s.queue.get(x).length() > 0,
    val e = s.queue.get(x).head()
    all {
      e.check != CWithdrawn,
      isDue(s, e),
      s.moqt.get(x).state == MNone,
      not(subscribersOf(s, e.ns).contains(x)),
      not(s.rec.get(x).contains(e.ns)),
      not(refusedBy(s, x, e.ns)),
      s' = { ...recordSent(s, x, e.ns),
        queue: s.queue.set(x, s.queue.get(x).tail()),
        stray: s.stray.set(x, s.stray.get(x).union(Set(e.ns))),
        reoffered: reofferedBy(s, x, e.ns),
      },
    },
  }

  // --- Publishers -------------------------------------------------------

  pure def setPub(st: State, p: str, t: PubTask): State = { ...st, pubTasks: st.pubTasks.set(p, t) }

  pure def without(bySub: str -> Set[Publication], q: Publication): str -> Set[Publication] =
    SUBSCRIBERS.mapBy(x => bySub.get(x).exclude(Set(q)))

  action announceAt(p: str, n: str, k: int): bool =
    val mine = { pub: p, ns: n, slot: k }
    all {
      not(s.pubs.contains(mine)),
      // A PUBLISH_NAMESPACE has a new Request ID, so no refusal covers it.
      val added = { ...s,
        pubs: s.pubs.union(Set(mine)),
        recPubs: without(s.recPubs, mine),
        refusedPubs: without(s.refusedPubs, mine),
        refusedAnnounced: without(s.refusedAnnounced, mine),
        refusedSeen: without(s.refusedSeen, mine),
      }
      s' = setPub(added, p, { ...idlePub, phase: PRouting, ns: n, slot: k }),
    }

  action announce(p: str): bool = all {
    s.pubTasks.get(p).phase == PIdle,
    nondet n = oneOf(NAMESPACES)
    nondet k = oneOf(SLOTS)
    announceAt(p, n, k),
  }

  // The route registered, PUBLISH_NAMESPACE_OK, then `notify_to_subscribers`.
  action publishRouted(p: str): bool = all {
    val t = s.pubTasks.get(p)
    all {
      t.phase == PRouting,
      val routed = { ...s, pubRoutes: s.pubRoutes.union(Set(t.ns)) }
      s' = setPub(enqueue(routed, entry(t.ns, CPublished, p)), p, idlePub),
    },
  }

  // Only a registration fails, so the route must not be held yet. The
  // rollback withdraws the namespace and reconciles its route.
  action publishRouteFailed(p: str): bool = all {
    val t = s.pubTasks.get(p)
    val mine = { pub: p, ns: t.ns, slot: t.slot }
    all {
      t.phase == PRouting,
      not(s.pubRoutes.contains(t.ns)),
      val left = { ...s, pubs: s.pubs.exclude(Set(mine)) }
      val withdrawn = enqueue(left, entry(t.ns, CWithdrawn, p))
      s' = setPub(reconcilePub(withdrawn, t.ns), p, idlePub),
    },
  }

  // draft-18 names the request; draft-14 (slot -1) ends all of the session's
  // publications of the namespace. A DONE of nothing published is ignored.
  action doneAt(p: str, n: str, k: int): bool =
    val ended = s.pubs.filter(q => q.pub == p and q.ns == n and (k == -1 or q.slot == k))
    val left = s.pubs.exclude(ended)
    all {
      ended != Set(),
      s' = setPub({ ...s, pubs: left }, p,
        { ...idlePub, phase: PUnregistered, ns: n, slot: k, reconciles: not(left.exists(q => q.ns == n)) }),
    }

  action publishNamespaceDone(p: str): bool = all {
    s.pubTasks.get(p).phase == PIdle,
    nondet n = oneOf(NAMESPACES)
    nondet k = oneOf(SLOTS.union(Set(-1)))
    doneAt(p, n, k),
  }

  // `notify_local_subscribers` queues the withdrawal for every subscriber,
  // then `withdraw_namespace_publication` reconciles the route. `send` skips
  // those another session still publishes the namespace for.
  action withdrawalRead(p: str): bool = all {
    val t = s.pubTasks.get(p)
    all {
      t.phase == PUnregistered,
      val queued = enqueue(s, entry(t.ns, CWithdrawn, p))
      s' = setPub(if (t.reconciles) reconcilePub(queued, t.ns) else queued, p, idlePub),
    },
  }

  // `remove_session` drops every publication of the session and returns the
  // namespaces no other session publishes, which the cleanup withdraws.
  action disconnect(p: str): bool = all {
    s.pubTasks.get(p).phase == PIdle,
    val own = s.pubs.filter(q => q.pub == p)
    val left = s.pubs.exclude(own)
    val leaving = own.map(q => q.ns).filter(n => not(left.exists(q => q.ns == n)))
    all {
      own != Set(),
      val gone = { ...s, pubs: left }
      s' =
        if (leaving == Set()) setPub(forgetPublisher(gone, p), p, idlePub)
        else setPub(gone, p, { ...idlePub, phase: PLeaving, leaving: leaving }),
    },
  }

  action leaveNext(p: str): bool = all {
    val t = s.pubTasks.get(p)
    all {
      t.phase == PLeaving,
      val n = first(t.leaving)
      val leaving = t.leaving.exclude(Set(n))
      val queued = reconcilePub(enqueue(s, entry(n, CWithdrawn, p)), n)
      s' =
        if (leaving == Set()) setPub(forgetPublisher(queued, p), p, idlePub)
        else setPub(queued, p, { ...t, ns: n, leaving: leaving }),
    },
  }

  // --- Subscribers ------------------------------------------------------

  action subscribeTo(x: str, f: str): bool = all {
    s.subTasks.get(x).phase == SIdle,
    s.moqt.get(x).state == MNone,
    s' = setSub({
      ...s,
      moqt: s.moqt.set(x, { state: MHeld, prefix: f, held: Set(), told: Set() }),
      subs: s.subs.union(Set({ sub: x, prefix: f })),
    }, x, { ...idleSub, phase: SRouting, prefix: f }),
  }

  action subscribeNamespace(x: str): bool = all {
    nondet f = oneOf(PREFIXES)
    subscribeTo(x, f),
  }

  // The route registered, SUBSCRIBE_NAMESPACE_OK (moqt sends the held
  // NAMESPACEs), then `NamespaceState::published_under`.
  action subscribeRouted(x: str): bool = all {
    val t = s.subTasks.get(x)
    val m = s.moqt.get(x)
    all {
      t.phase == SRouting,
      val answered = {
        ...s,
        subRoutes: s.subRoutes.union(Set(t.prefix)),
        moqt: s.moqt.set(x, { ...m, state: MActive, held: Set(), told: m.held }),
      }
      s' = offer(setSub(answered, x, { ...t, phase: SOffering }), x, publishedUnder(s, t.prefix)),
    },
  }

  // `forget_refused_announcements` after the error, or
  // `NamespaceState::forget_announced` of an UNSUBSCRIBE_NAMESPACE.
  pure def forgetUnder(st: State, x: str, f: str): State = {
    val forgotten = keepRecords(st, x, n => not(under(n, f)))
    { ...forgotten, stray: st.stray.set(x, st.stray.get(x).filter(n => not(under(n, f)))) }
  }

  action subscribeRouteFailed(x: str): bool = all {
    val t = s.subTasks.get(x)
    all {
      t.phase == SRouting,
      not(s.subRoutes.contains(t.prefix)),
      s' = setSub({ ...s, subs: s.subs.exclude(Set({ sub: x, prefix: t.prefix })) }, x, { ...t, phase: SFailing }),
    },
  }

  // The prefix's route reconciled again, then SUBSCRIBE_NAMESPACE_ERROR:
  // moqt drops the subscription with what it held.
  action subscribeRefused(x: str): bool = all {
    val t = s.subTasks.get(x)
    all {
      t.phase == SFailing,
      val refused = { ...reconcileSub(s, t.prefix), moqt: s.moqt.set(x, noMoqtSub) }
      s' = setSub(forgetUnder(refused, x, t.prefix), x, idleSub),
    },
  }

  action updatePrefix(x: str): bool = all {
    s.subTasks.get(x).phase == SIdle,
    val m = s.moqt.get(x)
    all {
      m.state == MActive,
      nondet g = oneOf(PREFIXES.exclude(Set(m.prefix)))
      s' = setSub({ ...s, subs: s.subs.union(Set({ sub: x, prefix: g })) }, x,
        { ...idleSub, phase: URouting, prefix: m.prefix, target: g }),
    },
  }

  // The route registered, then `handler.ok()`: moqt moves the subscription
  // and forgets what the new prefix leaves out.
  action updateRouted(x: str): bool = all {
    val t = s.subTasks.get(x)
    val m = s.moqt.get(x)
    all {
      t.phase == URouting,
      val moved = { ...m, prefix: t.target, told: m.told.filter(n => under(n, t.target)) }
      val routed = { ...s, subRoutes: s.subRoutes.union(Set(t.target)) }
      s' = setSub({ ...routed, moqt: s.moqt.set(x, moved) }, x, { ...t, phase: UReleasing }),
    },
  }

  action updateRouteFailed(x: str): bool = all {
    val t = s.subTasks.get(x)
    all {
      t.phase == URouting,
      not(s.subRoutes.contains(t.target)),
      s' = setSub({ ...s, subs: s.subs.exclude(Set({ sub: x, prefix: t.target })) }, x, { ...t, phase: UFailing }),
    },
  }

  // A refused update ends the subscription; moqt reports it as
  // UNSUBSCRIBE_NAMESPACE of the old prefix, which the session handles next.
  action updateRefused(x: str): bool = all {
    val t = s.subTasks.get(x)
    all {
      t.phase == UFailing,
      val refused = forgetUnder({ ...reconcileSub(s, t.target), moqt: s.moqt.set(x, noMoqtSub) }, x, t.target)
      s' = setSub(refused, x, { ...idleSub, phase: UnReleasing, prefix: t.prefix }),
    },
  }

  action updateReleased(x: str): bool = all {
    val t = s.subTasks.get(x)
    all {
      t.phase == UReleasing,
      s' = setSub(releaseSub(s, x, t.prefix), x, { ...t, phase: UForgetting }),
    },
  }

  // `NamespaceState::forget_announced`, then `published_under` less what the
  // old prefix covered (`Offer::was_offered`).
  action updateForgot(x: str): bool = all {
    val t = s.subTasks.get(x)
    all {
      t.phase == UForgetting,
      val offered = publishedUnder(s, t.target).filter(n => not(under(n, t.prefix)))
      val forgotten = keepRecords(s, x, n => not(under(n, t.prefix)) or under(n, t.target))
      s' = offer(setSub(forgotten, x, { ...t, phase: SOffering, prefix: t.target, target: "" }), x, offered),
    },
  }

  // The client cancels the subscription; moqt forgets what it advertised.
  action unsubscribeNamespace(x: str): bool = all {
    s.subTasks.get(x).phase == SIdle,
    val m = s.moqt.get(x)
    all {
      m.state == MActive,
      s' = setSub({ ...s, moqt: s.moqt.set(x, noMoqtSub) }, x, { ...idleSub, phase: UnReleasing, prefix: m.prefix }),
    },
  }

  // `UnsubscribeNamespace::handle` leaves the directory and
  // `NamespaceState::forget_announced` under one lock.
  action unsubscribeReleased(x: str): bool = all {
    val t = s.subTasks.get(x)
    all {
      t.phase == UnReleasing,
      val released = releaseSub(s, x, t.prefix)
      s' = setSub(forgetUnder(released, x, t.prefix), x, idleSub),
    },
  }

  // The announcement a refusal or cancellation left to make, which the same
  // job of the queue makes before the next entry
  // (`NamespaceRegistry::decline`), decided only while a subscription of
  // the session covers the namespace
  // (`AnnouncementKind::PublishedAfterDecline`). Only draft-14 refuses, and it
  // sends the PUBLISH_NAMESPACE also when the client has unsubscribed and the
  // relay has not handled that yet.
  action offerAgain(x: str): bool = all {
    s.again.get(x) != Set(),
    val n = first(s.again.get(x))
    val taken = { ...s, again: s.again.set(x, s.again.get(x).exclude(Set(n))) }
    val wanted = published(s, n) and subscribersOf(s, n).contains(x)
    val r = if (wanted) record(taken, x, n, Announcement) else { st: taken, sent: false }
    val crossed = wanted and s.moqt.get(x).state == MNone
      and not(s.rec.get(x).contains(n)) and not(refusedBy(s, x, n))
    val recorded = recordSent(taken, x, n)
    s' =
      if (crossed)
        { ...recorded,
          stray: recorded.stray.set(x, recorded.stray.get(x).union(Set(n))),
          reoffered: reofferedBy(taken, x, n),
        }
      else if (r.sent) deliver(r.st, x, n, Announcement)
      else r.st,
  }

  // The subscriber refuses a forwarded PUBLISH_NAMESPACE with
  // PUBLISH_NAMESPACE_ERROR (draft-14 §9.25).
  action refuse(x: str, n: str): bool = all {
    s.again.get(x) == Set(),
    toldTo(s, x).contains(n) and s.rec.get(x).contains(n),
    s' = decline(s, x, n),
  }

  action refuseNamespace(x: str): bool = all {
    nondet n = oneOf(NAMESPACES)
    refuse(x, n),
  }

  // The subscriber cancels an accepted PUBLISH_NAMESPACE with
  // PUBLISH_NAMESPACE_CANCEL (draft-14 §6.2, §9.27), which can follow its own
  // refusal.
  action cancelNamespace(x: str): bool = all {
    nondet n = oneOf(NAMESPACES)
    val accepted = toldTo(s, x).contains(n) or s.refusedPubs.get(x).exists(q => q.ns == n)
    all {
      s.again.get(x) == Set(),
      accepted,
      s' = decline(s, x, n),
    },
  }

  action step = any {
    nondet p = oneOf(PUBLISHERS)
    any {
      announce(p), publishRouted(p), publishRouteFailed(p), publishNamespaceDone(p),
      withdrawalRead(p), disconnect(p), leaveNext(p),
    },
    nondet x = oneOf(SUBSCRIBERS)
    any {
      subscribeNamespace(x), subscribeRouted(x), subscribeRouteFailed(x), subscribeRefused(x),
      updatePrefix(x), updateRouted(x), updateRouteFailed(x), updateRefused(x),
      updateReleased(x), updateForgot(x),
      unsubscribeNamespace(x), unsubscribeReleased(x),
      send(x), sendWithoutSubscription(x), offerAgain(x), refuseNamespace(x), cancelNamespace(x),
    },
  }

  // `step` for the model-based test, without prefix updates.
  action traceStep = any {
    nondet p = oneOf(PUBLISHERS)
    any {
      announce(p), publishRouted(p), publishRouteFailed(p), publishNamespaceDone(p),
      withdrawalRead(p), disconnect(p), leaveNext(p),
    },
    nondet x = oneOf(SUBSCRIBERS)
    any {
      subscribeNamespace(x), subscribeRouted(x), subscribeRouteFailed(x), subscribeRefused(x),
      unsubscribeNamespace(x), unsubscribeReleased(x),
      send(x),
    },
  }

  // --- Properties -------------------------------------------------------

  // Every request is answered and nothing waits to be sent.
  val quiescent: bool = and {
    PUBLISHERS.forall(p => s.pubTasks.get(p).phase == PIdle),
    SUBSCRIBERS.forall(x => and {
      s.subTasks.get(x).phase == SIdle,
      s.queue.get(x).length() == 0,
      s.again.get(x) == Set(),
    }),
  }

  // With nothing in flight, a subscriber has been told, net, only published
  // namespaces under its prefix, and each of them unless it refused or
  // cancelled every publication the namespace has. A PUBLISH_NAMESPACE sent
  // without a subscription gets no DONE, so it is left out of the first.
  val quiescentToldMatchesDirectory: bool =
    quiescent implies SUBSCRIBERS.forall(x => {
      val m = s.moqt.get(x)
      val wanted = if (m.state == MActive) publishedUnder(s, m.prefix) else Set()
      and {
        toldTo(s, x).exclude(s.stray.get(x)).subseteq(wanted),
        wanted.forall(n => toldTo(s, x).contains(n) or publicationsOf(s, n).subseteq(s.refusedSeen.get(x))),
      }
    })

  // With nothing in flight, the relay's record of a session is what the
  // session was told: a namespace recorded but not told is never announced,
  // one told but not recorded never withdrawn.
  val quiescentRecordMatchesTold: bool =
    quiescent implies SUBSCRIBERS.forall(x => s.rec.get(x) == toldTo(s, x))

  // The relay never announces a namespace the subscriber was told of and not
  // told the end of (moqt swallows it on a subscription on draft-18).
  val noDuplicateAnnouncement: bool = not(s.duplicate)

  // The relay never withdraws a namespace from a subscription covering it
  // that was not told of it. Once the subscription ended or moved, moqt
  // drops the DONE, and the subscriber counts the namespaces as ended.
  val noDoneForUntold: bool = not(s.untoldDone)

  // The relay announces a namespace only to a subscription covering it;
  // otherwise moqt sends it as a PUBLISH_NAMESPACE request outside any.
  val noStrayAnnouncement: bool = not(s.strayAnnounced)

  // A publication whose announcement the subscriber refused or cancelled is not announced to it
  // again, though SUBSCRIBE_NAMESPACE and PUBLISH_NAMESPACE both offer it.
  val noRefusedReoffer: bool = not(s.reoffered)

  val safety: bool = and {
    quiescentToldMatchesDirectory,
    quiescentRecordMatchesTold,
    noDuplicateAnnouncement,
    noDoneForUntold,
    noStrayAnnouncement,
    noRefusedReoffer,
  }
}

// mbt: modules::namespace_registry::model_based_tests::the_code_follows_every_trace_of_the_model --step traceStep --max-steps 30
module relay_namespace_announcements {
  import namespace_announcements(
    PUBLISHERS = Set("p1", "p2"),
    SUBSCRIBERS = Set("x1", "x2"),
    NAMESPACES = Set("a/b", "a/c"),
    PREFIXES = Set("a", "a/b"),
    UNDER = Set(("a", "a/b"), ("a", "a/c"), ("a/b", "a/b")),
    ORDER = ["x1", "x2", "a/b", "a/c"],
  ).*
}

// The orders around a refusal, scripted: `test.sh` runs them.
module relay_namespace_announcements_refusals {
  import namespace_announcements(
    PUBLISHERS = Set("p1", "p2"),
    SUBSCRIBERS = Set("x1", "x2"),
    NAMESPACES = Set("a/b", "a/c"),
    PREFIXES = Set("a", "a/b"),
    UNDER = Set(("a", "a/b"), ("a", "a/c"), ("a/b", "a/b")),
    ORDER = ["x1", "x2", "a/b", "a/c"],
  ).*

  // x1 subscribes to `a` and p1 publishes a/b, which waits in the queue of x1.
  run publishedToASubscriber =
    init
      .then(subscribeTo("x1", "a"))
      .then(subscribeRouted("x1"))
      .then(announceAt("p1", "a/b", 0))
      .then(publishRouted("p1"))

  // The announcement crosses UNSUBSCRIBE_NAMESPACE, and its refusal arrives
  // after the next subscription skipped it: that one is told.
  run refuseThenResubscribeTest =
    publishedToASubscriber
      .then(unsubscribeNamespace("x1"))
      .then(unsubscribeReleased("x1"))
      .then(sendWithoutSubscription("x1"))
      .then(subscribeTo("x1", "a"))
      .then(subscribeRouted("x1"))
      .then(send("x1"))
      .then(refuse("x1", "a/b"))
      .then(offerAgain("x1"))
      .expect(toldTo(s, "x1") == Set("a/b"))

  // p2 publishes a/b before x1's refusal arrives: x1 is told once more, and
  // nothing after it refused that too.
  run secondPublisherBeforeTheRefusalTest =
    publishedToASubscriber
      .then(send("x1"))
      .then(announceAt("p2", "a/b", 0))
      .then(publishRouted("p2"))
      .then(send("x1"))
      .then(refuse("x1", "a/b"))
      .then(offerAgain("x1"))
      .expect(toldTo(s, "x1") == Set("a/b"))
      .then(refuse("x1", "a/b"))
      .then(offerAgain("x1"))
      .expect(toldTo(s, "x1") == Set())

  // p1 publishes a/b with two requests and withdraws one after x1's refusal:
  // the refusal stands.
  run withdrawOneOfTwoAfterTheRefusalTest =
    publishedToASubscriber
      .then(announceAt("p1", "a/b", 1))
      .then(publishRouted("p1"))
      .then(send("x1"))
      .then(send("x1"))
      .then(refuse("x1", "a/b"))
      .then(offerAgain("x1"))
      .then(doneAt("p1", "a/b", 1))
      .then(withdrawalRead("p1"))
      .then(send("x1"))
      .expect(s.refusedPubs.get("x1").exists(q => q.ns == "a/b"))

  // x1 refuses and unsubscribes before the next turn: nothing is sent.
  run refuseThenUnsubscribeTest =
    publishedToASubscriber
      .then(send("x1"))
      .then(refuse("x1", "a/b"))
      .then(unsubscribeNamespace("x1"))
      .then(unsubscribeReleased("x1"))
      .then(offerAgain("x1"))
      .expect(toldTo(s, "x1") == Set() and s.rec.get("x1") == Set())
}
